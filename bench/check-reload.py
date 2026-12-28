#!/usr/bin/env python3
"""Check bin/dictate-reload in a throwaway checkout, HOME and runtime dir.

systemctl and pgrep are stubs, so no real service or overlay is touched.
"""
import fcntl
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]


class Sandbox:
    def __init__(self, tmp, link="installed"):
        self.home, self.run_dir, self.stubs = tmp / "home", tmp / "run", tmp / "stubs"
        self.repo = self.checkout(tmp / "repo")
        self.lib = self.home / ".local/lib/dictate"
        self.installed = self.lib / "dictate"
        self.log = tmp / "restarts"
        self.pid_file = tmp / "pid"
        self.pid_file.write_text("0")
        for d in (self.home / ".local/bin", self.run_dir, self.stubs):
            d.mkdir(parents=True)
        target = self.installed if link == "installed" else self.repo / "target/release/dictate"
        (self.home / ".local/bin/dictate").symlink_to(target)
        self.stub("systemctl", f'case "$2" in show) cat "{self.pid_file}" ;; '
                               f'try-restart) shift 2; echo "$@" >> "{self.log}" ;; esac')
        self.stub("pgrep", "exit 1")

    def checkout(self, path):
        (path / "bin").mkdir(parents=True)
        shutil.copy2(ROOT / "bin/dictate-reload", path / "bin")
        (path / "bin/dictate-overlay").write_text("#!/bin/sh\n")
        (path / "bin/dictate-overlay").chmod(0o755)
        return path

    def stub(self, name, body):
        path = self.stubs / name
        path.write_text(f"#!/usr/bin/env bash\n{body}\n")
        path.chmod(0o755)

    def build(self, version, repo=None):
        """Publish like cargo: a new inode replaces the old one. Bash stands in
        for dictate; bytes after an ELF file's end don't stop it from running."""
        binary = (repo or self.repo) / "target/release/dictate"
        binary.parent.mkdir(parents=True, exist_ok=True)
        binary.unlink(missing_ok=True)
        binary.write_bytes(Path(shutil.which("bash")).read_bytes() + version.encode())
        binary.chmod(0o755)
        return binary.read_bytes()

    def reload(self, repo=None, wait=True):
        env = {k: v for k, v in os.environ.items() if not k.startswith("DICTATE_")}
        env.update(HOME=str(self.home), DICTATE_RUNDIR=str(self.run_dir),
                   PATH=f"{self.stubs}:{env['PATH']}")
        proc = subprocess.Popen([(repo or self.repo) / "bin/dictate-reload", "--if-changed"], env=env)
        if wait:
            assert proc.wait(timeout=10) == 0
        return proc

    def restarts(self):
        return self.log.read_text().splitlines() if self.log.exists() else []


def run_service(binary):
    # A builtin that blocks on the open pipe, so the process stays this binary.
    return subprocess.Popen([binary, "-c", "read; :"], stdin=subprocess.PIPE)


def check_install_and_clean(box):
    first = box.build("v1")
    box.reload()
    assert box.installed.read_bytes() == first
    assert os.access(box.installed, os.X_OK)
    assert (box.lib / "dictate-overlay").samefile(box.repo / "bin/dictate-overlay")

    service = run_service(box.installed)
    try:
        box.pid_file.write_text(str(service.pid))
        box.reload()
        assert box.restarts() == [], "restarted a current service"
        shutil.rmtree(box.repo / "target")
        box.reload()
        assert box.installed.read_bytes() == first, "cargo clean lost the installed copy"
        assert not os.readlink(f"/proc/{service.pid}/exe").endswith("(deleted)")
        second = box.build("v2")
        box.reload()
        assert box.installed.read_bytes() == second
        assert box.restarts() == ["dictate-daemon.service dictate-hotkey.service"]
    finally:
        service.kill()
        service.wait()
    assert sorted(p.name for p in box.lib.iterdir()) == ["dictate", "dictate-overlay"]


def check_waits_for_dictation(box):
    first = box.build("v1")
    box.reload()
    second = box.build("v2")
    with open(box.run_dir / "dictate-reload.lock", "a") as lock:
        fcntl.flock(lock, fcntl.LOCK_SH)
        proc = box.reload(wait=False)
        time.sleep(1.5)
        assert proc.poll() is None and box.installed.read_bytes() == first
    assert proc.wait(timeout=10) == 0
    assert box.installed.read_bytes() == second


def check_other_checkout_is_ignored(box):
    first = box.build("v1")
    box.reload()
    other = box.checkout(box.repo.parent / "other")
    box.build("v2", other)
    box.reload(other)
    assert box.installed.read_bytes() == first


def check_direct_link(box):
    first = box.build("v1")
    box.reload()
    assert box.installed.read_bytes() == first, "copy not ready before the link moves"
    service = run_service(box.repo / "target/release/dictate")
    try:
        box.pid_file.write_text(str(service.pid))
        box.reload()
        assert box.restarts() == []
        box.build("v2")
        box.reload()
        assert len(box.restarts()) == 1
    finally:
        service.kill()
        service.wait()


def main():
    for check, link in ((check_install_and_clean, "installed"), (check_waits_for_dictation, "installed"),
                        (check_other_checkout_is_ignored, "installed"), (check_direct_link, "target")):
        with tempfile.TemporaryDirectory(prefix="dictate-reload-") as tmp:
            check(Sandbox(Path(tmp), link))
        print("ok", check.__name__)


if __name__ == "__main__":
    main()
