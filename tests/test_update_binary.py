import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

from _load import REPO

SCRIPT = Path(REPO) / "bin" / "update-binary"
ASSET = "token-ladder-linux-x86_64"

STUB_GH = """#!/usr/bin/env python3
import json, os, shutil, sys
args = sys.argv[1:]
with open(os.environ["STUB_GH_LOG"], "a") as log:
    log.write(json.dumps(args) + "\\n")
if os.environ.get("STUB_GH_FAIL"):
    print("HTTP 404: release not found", file=sys.stderr)
    sys.exit(1)
dest = args[args.index("-D") + 1]
patterns = [args[i + 1] for i, a in enumerate(args) if a == "-p"]
source = os.environ["STUB_RELEASE_DIR"]
for name in os.listdir(source):
    if name in patterns:
        shutil.copy(os.path.join(source, name), os.path.join(dest, name))
"""


class UpdateBinaryTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.stub_bin = self.root / "stub-bin"
        self.stub_bin.mkdir()
        gh = self.stub_bin / "gh"
        gh.write_text(STUB_GH)
        gh.chmod(0o755)
        self.release = self.root / "release"
        self.release.mkdir()
        self.log = self.root / "gh.log"
        self.target = self.root / "checkout" / "rust" / "target" / "release" / "token-ladder"
        self.env = dict(os.environ, PATH=f"{self.stub_bin}{os.pathsep}{os.environ['PATH']}",
                        STUB_GH_LOG=str(self.log), STUB_RELEASE_DIR=str(self.release))

    def publish(self, body, checksum_body=None, commit="abc1234"):
        binary = self.release / ASSET
        binary.write_text(body)
        digest = hashlib.sha256((checksum_body if checksum_body is not None else body).encode()).hexdigest()
        (self.release / f"{ASSET}.sha256").write_text(f"{digest}  {ASSET}\n")
        (self.release / "release-meta.json").write_text(json.dumps({"commit": commit}))

    def install_old(self):
        self.target.parent.mkdir(parents=True)
        self.target.write_text("#!/bin/sh\necho token-ladder 0.0.1\n")
        self.target.chmod(0o755)
        return self.target.stat().st_ino

    def run_update(self, *extra):
        return subprocess.run([sys.executable, str(SCRIPT), "--target", str(self.target), *extra],
                              env=self.env, capture_output=True, text=True)

    def assert_untouched(self):
        self.assertEqual(self.target.read_text(), "#!/bin/sh\necho token-ladder 0.0.1\n")
        self.assertEqual(sorted(p.name for p in self.target.parent.iterdir()), ["token-ladder"])

    def test_verified_binary_replaces_target_by_rename(self):
        old_inode = self.install_old()
        new_body = "#!/bin/sh\necho token-ladder 9.9.9\n"
        self.publish(new_body)
        result = self.run_update()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("token-ladder 9.9.9", result.stdout)
        self.assertIn("abc1234", result.stdout)
        self.assertEqual(self.target.read_text(), new_body)
        self.assertEqual(self.target.stat().st_mode & 0o777, 0o755)
        self.assertNotEqual(self.target.stat().st_ino, old_inode)
        self.assertEqual(sorted(p.name for p in self.target.parent.iterdir()), ["token-ladder"])
        calls = [json.loads(line) for line in self.log.read_text().splitlines()]
        self.assertEqual(len(calls), 1)
        self.assertEqual(calls[0][:5], ["release", "download", "latest-linux", "-R", "valentinyeo/token-ladder"])

    def test_checksum_mismatch_leaves_target_untouched(self):
        self.install_old()
        self.publish("#!/bin/sh\necho token-ladder 9.9.9\n", checksum_body="something else")
        result = self.run_update()
        self.assertEqual(result.returncode, 1)
        self.assertIn("checksum mismatch", result.stderr)
        self.assert_untouched()

    def test_checksum_for_another_file_is_refused(self):
        self.install_old()
        self.publish("#!/bin/sh\necho token-ladder 9.9.9\n")
        checksum = self.release / f"{ASSET}.sha256"
        checksum.write_text(checksum.read_text().replace(ASSET, "release-meta.json"))
        result = self.run_update()
        self.assertEqual(result.returncode, 1)
        self.assertIn("must list exactly", result.stderr)
        self.assert_untouched()

    def test_binary_that_fails_to_run_leaves_target_untouched(self):
        self.install_old()
        self.publish("#!/bin/sh\nexit 3\n")
        result = self.run_update()
        self.assertEqual(result.returncode, 1)
        self.assertIn("--version exited 3", result.stderr)
        self.assert_untouched()

    def test_staged_binary_must_find_config_from_its_own_path(self):
        config = self.root / "checkout" / "config.json"
        config.parent.mkdir(parents=True)
        config.write_text("{}")
        smoke = self.root / "smoke.log"
        self.env.update(SMOKE_LOG=str(smoke), TOKEN_LADDER_CONFIG="/nowhere/config.json",
                        TOKEN_LADDER_ROOT="/nowhere")
        self.publish('#!/bin/sh\n'
                     'if [ "$1" = pools ]; then\n'
                     '  dir=$(dirname "$0")\n'
                     '  while [ "$dir" != / ] && [ ! -f "$dir/config.json" ]; do dir=$(dirname "$dir"); done\n'
                     '  [ -f "$dir/config.json" ] || exit 1\n'
                     '  echo "$* $dir config=${TOKEN_LADDER_CONFIG:-unset} root=${TOKEN_LADDER_ROOT:-unset}" > "$SMOKE_LOG"\n'
                     'fi\n'
                     'echo token-ladder 9.9.9\n')
        result = self.run_update()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(smoke.read_text(), f"pools --json {config.parent} config=unset root=unset\n")

    def test_binary_that_cannot_find_config_leaves_target_untouched(self):
        self.install_old()
        (self.root / "checkout" / "config.json").write_text("{}")
        self.publish('#!/bin/sh\n'
                     'if [ "$1" = pools ]; then echo "cannot read /home/runner/config.json" >&2; exit 1; fi\n'
                     'echo token-ladder 9.9.9\n')
        result = self.run_update()
        self.assertEqual(result.returncode, 1)
        self.assertIn("cannot find config.json", result.stderr)
        self.assertIn("/home/runner/config.json", result.stderr)
        self.assert_untouched()

    def test_config_check_is_skipped_without_a_config_above_target(self):
        self.install_old()
        self.publish('#!/bin/sh\nif [ "$1" = pools ]; then exit 1; fi\necho token-ladder 9.9.9\n')
        result = self.run_update()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("token-ladder 9.9.9", result.stdout)

    def test_download_failure_leaves_target_untouched(self):
        self.install_old()
        self.env["STUB_GH_FAIL"] = "1"
        result = self.run_update()
        self.assertEqual(result.returncode, 1)
        self.assertIn("release not found", result.stderr)
        self.assert_untouched()

    def test_missing_target_directory_is_created(self):
        self.publish("#!/bin/sh\necho token-ladder 9.9.9\n")
        result = self.run_update()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.target.stat().st_mode & 0o777, 0o755)


if __name__ == "__main__":
    unittest.main()
