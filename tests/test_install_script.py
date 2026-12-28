import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
INSTALL_SCRIPT = REPO_ROOT / "install.sh"


def run_command(command: list[str], cwd: Path) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        command,
        cwd=str(cwd),
        capture_output=True,
        text=True,
        check=False,
    )


def run_git(cwd: Path, *args: str) -> subprocess.CompletedProcess[str]:
    result = run_command(["git", "-C", str(cwd), *args], cwd)
    if result.returncode != 0:
        raise AssertionError(f"git {' '.join(args)} failed: {result.stderr}")
    return result


class InstallScriptGitCheckTests(unittest.TestCase):
    def make_repo(self, root: Path) -> tuple[Path, Path]:
        origin = root / "origin.git"
        repo = root / "repo"
        init_bare = run_command(["git", "init", "--bare", str(origin)], root)
        self.assertEqual(init_bare.returncode, 0, init_bare.stderr)
        run_git(origin, "symbolic-ref", "HEAD", "refs/heads/test")
        repo.mkdir()
        run_git(repo, "init")
        run_git(repo, "config", "user.email", "test@example.com")
        run_git(repo, "config", "user.name", "Test User")
        run_git(repo, "checkout", "-b", "test")
        (repo / "README.md").write_text("initial\n", encoding="utf-8")
        run_git(repo, "add", "README.md")
        run_git(repo, "commit", "-m", "initial commit")
        run_git(repo, "remote", "add", "origin", str(origin))
        run_git(repo, "push", "-u", "origin", "test")
        run_git(repo, "branch", "main")
        run_git(repo, "push", "origin", "main")
        run_git(repo, "checkout", "test")
        return repo, origin

    def install_git_check(self, repo: Path, *extra_args: str) -> subprocess.CompletedProcess[str]:
        shutil.copy2(INSTALL_SCRIPT, repo / "install.sh")
        return run_command(["bash", str(repo / "install.sh"), "--check-git-only", *extra_args], repo)

    def test_branch_tracking_origin_main_fails(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo, _origin = self.make_repo(Path(tmp))
            run_git(repo, "branch", "--set-upstream-to=origin/main", "test")
            result = self.install_git_check(repo)
            self.assertNotEqual(result.returncode, 0, result.stdout)
            self.assertIn(
                "git branch --set-upstream-to=origin/test test",
                result.stderr,
            )
            self.assertIn("tracks origin/main", result.stderr)

    def test_branch_behind_upstream_fails_unless_allow_stale(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo, origin = self.make_repo(root)
            other = root / "other"
            clone_result = run_command(["git", "clone", str(origin), str(other)], root)
            self.assertEqual(clone_result.returncode, 0, clone_result.stderr)
            run_git(other, "config", "user.email", "test@example.com")
            run_git(other, "config", "user.name", "Test User")
            (other / "README.md").write_text("remote update\n", encoding="utf-8")
            run_git(other, "commit", "-am", "remote update")
            run_git(other, "push", "origin", "test")
            run_git(repo, "fetch", "origin")

            result = self.install_git_check(repo)
            self.assertNotEqual(result.returncode, 0, result.stdout)
            self.assertIn("is 1 commit(s) behind origin/test", result.stderr)
            self.assertIn("git pull --ff-only", result.stderr)

            allowed = self.install_git_check(repo, "--allow-stale")
            self.assertEqual(allowed.returncode, 0, allowed.stderr)
            self.assertIn("Git checkout: branch=test", allowed.stdout)

    def test_branch_up_to_date_succeeds(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo, _origin = self.make_repo(Path(tmp))
            result = self.install_git_check(repo)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("Git checkout: branch=test", result.stdout)
            self.assertIn("upstream=origin/test", result.stdout)

    def test_detached_head_at_origin_test_succeeds(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo, _origin = self.make_repo(Path(tmp))
            run_git(repo, "checkout", "--detach", "origin/test")
            result = self.install_git_check(repo)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("Git checkout: branch=HEAD", result.stdout)
            self.assertIn("upstream=none", result.stdout)


if __name__ == "__main__":
    unittest.main()
