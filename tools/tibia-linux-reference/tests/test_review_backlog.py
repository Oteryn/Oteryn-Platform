from __future__ import annotations

import hashlib
import io
import os
import subprocess
import tarfile
import tempfile
import unittest
from pathlib import Path
from unittest import mock

import official_identity_probe as probe
from tibia_linux_reference import HarnessError, launcher
from tibia_linux_reference.identity import ApprovedIdentity
from tibia_linux_reference.security import sanitized_child_environment

ROOT = Path(__file__).resolve().parent.parent


class LinuxReferenceReviewTests(unittest.TestCase):
    def test_luks_mount_inspection_exits_on_lsblk_failure(self):
        script = (ROOT / "official_evidence_luks_setup.sh").read_text()
        start = script.index('root_source="$(findmnt')
        end = script.index("# Only a deliberately blank", start)
        mount_check = script[start:end]
        result = subprocess.run(
            ["bash", "-c", """
set -euo pipefail
fail() { printf '%s\\n' "$*" >&2; exit 2; }
findmnt() { printf '/root-system\\n'; }
lsblk() { return 1; }
device=/fixture-device
""" + mount_check],
            capture_output=True, text=True,
        )
        self.assertEqual(2, result.returncode)
        self.assertIn("lsblk could not inspect", result.stderr)

    def test_archive_replacement_does_not_mix_package_hash_and_members(self):
        with tempfile.TemporaryDirectory() as directory:
            original = Path(directory) / "package.tar.gz"
            replacement = Path(directory) / "replacement.tar.gz"
            for path, name in ((original, "original"), (replacement, "replacement")):
                with tarfile.open(path, "w:gz") as archive:
                    member = tarfile.TarInfo(name)
                    member.size = 5
                    archive.addfile(member, io.BytesIO(b"plain"))
            original_digest = hashlib.sha256(original.read_bytes()).hexdigest()
            tar_open = tarfile.open

            def replace_at_tar_open(*args, **kwargs):
                replacement.replace(original)
                return tar_open(*args, **kwargs)

            with mock.patch.object(tarfile, "open", side_effect=replace_at_tar_open):
                evidence = probe.inspect_archive(original, probe.OFFICIAL_SOURCE)
        self.assertEqual(original_digest, evidence["package_sha256"])
        self.assertEqual(["original"], evidence["archive_members"])

    def test_nonobject_approved_identity_reports_harness_error(self):
        with tempfile.TemporaryDirectory() as directory:
            identity = Path(directory) / "identity.json"
            for document in ("null", "1", "[{}]"):
                with self.subTest(document=document):
                    identity.write_text(document)
                    with self.assertRaisesRegex(HarnessError, "approved identity fields"):
                        ApprovedIdentity.load(identity)

    def test_timeout_removes_synthetic_profile_after_process_stops(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            process = mock.Mock(pid=15, stdin=io.BytesIO(), returncode=None)
            process.communicate.side_effect = subprocess.TimeoutExpired("fixture", 15)
            process.poll.return_value = None

            def stopped(*, timeout):
                self.assertEqual(1, len(list(root.rglob("profile-*"))))
                process.poll.return_value = -15
                return -15

            process.wait.side_effect = stopped
            with mock.patch.multiple(
                launcher, run_preflight=mock.Mock(return_value={"network_prefix": []}),
                read_proc_bytes=mock.Mock(return_value=b""),
            ), mock.patch.object(launcher.subprocess, "Popen", return_value=process), mock.patch.object(
                launcher.os, "killpg"
            ) as kill:
                with self.assertRaisesRegex(HarnessError, "exceeded its bounded runtime"):
                    launcher.run_synthetic_dry_run(repo_root=root, evidence_root=root)
                kill.assert_called_once_with(15, launcher.signal.SIGTERM)
            self.assertEqual([], list(root.rglob("profile-*")))

    def test_official_launcher_checks_executed_client_after_wrapper(self):
        process = mock.Mock(pid=15)
        process.poll.return_value = None
        executable = Path("/fixture-client")
        expected_metadata = (16, "isolated", ["lo"])

        def samefile(path, expected):
            self.assertEqual(executable, expected)
            if path.parent.name == "15":
                raise PermissionError
            return True

        def read_children(path):
            self.assertEqual(Path("/proc/15/task/15/children"), path)
            return "16"

        with mock.patch.object(Path, "samefile", samefile), mock.patch.object(
            Path, "read_text", read_children
        ), mock.patch.object(os, "readlink", return_value="host"), mock.patch.object(
            launcher, "_network_metadata", return_value=expected_metadata[1:]
        ) as metadata:
            self.assertEqual(expected_metadata, launcher._wait_for_official_client(process, executable))
            metadata.assert_called_once_with(16)

    def test_local_x11_authority_survives_profile_home_replacement(self):
        with tempfile.TemporaryDirectory() as directory:
            home = Path(directory)
            profile = home / "profile"
            explicit = home / "session-authority"
            default = home / ".Xauthority"
            explicit.touch()
            default.touch()

            for configured, expected in (({}, default), ({"XAUTHORITY": str(explicit)}, explicit)):
                with self.subTest(configured=configured), mock.patch.dict(
                    os.environ, {"HOME": str(home), "DISPLAY": ":9", **configured}, clear=True
                ):
                    child = sanitized_child_environment(profile)
                    self.assertEqual(str(profile), child["HOME"])
                    self.assertEqual(str(expected), child["XAUTHORITY"])


if __name__ == "__main__":
    unittest.main()
