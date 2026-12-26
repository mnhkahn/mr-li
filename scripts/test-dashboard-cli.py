#!/usr/bin/env python3
"""Regression tests for Phase 4: dashboard/onboard/agent CLI and personal-default hygiene."""

from pathlib import Path
import os
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parent.parent
MRLI = ROOT / "scripts" / "mrli.sh"

FORBIDDEN_PROD_LITERALS = (
    "cli_aa9b39cf2f789eef",
    "person.jia_ting_guan_li_yuan",
    "https://www.cyeam.com/geek",
    "https://www.cyeam.com/api/slogan",
    "https://www.cyeam.com/api/calendar/dates",
)


def run_cli(*args: str, env_override: dict[str, str] | None = None) -> subprocess.CompletedProcess[str]:
    env = os.environ.copy()
    if env_override:
        env.update(env_override)
    return subprocess.run(
        ["/bin/bash", str(MRLI), *args],
        cwd=ROOT,
        env=env,
        text=True,
        capture_output=True,
        check=False,
    )


def test_cli_help_and_agent_list() -> None:
    with tempfile.TemporaryDirectory(prefix="mr-li-dash-cli-") as tmp:
        isolated_env = {"MR_LI_ENV": str(Path(tmp) / "nonexistent.env")}

        for args, expected in (
            (("onboard", "--help"), "Usage: scripts/mrli.sh onboard"),
            (("agent", "--help"), "Usage: scripts/mrli.sh agent"),
            (("agent", "list"), "openrouter"),
            (("dashboard", "--help"), "Usage: scripts/mrli.sh dashboard"),
        ):
            proc = run_cli(*args, env_override=isolated_env)
            assert proc.returncode == 0, f"{args} failed: rc={proc.returncode} stderr={proc.stderr!r}"
            assert expected in proc.stdout, f"{args} missing {expected!r} in stdout: {proc.stdout!r}"


def strip_cfg_test_tail(source: str) -> str:
    marker = "#[cfg(test)]"
    idx = source.find(marker)
    return source if idx == -1 else source[:idx]


def test_src_has_no_personal_literals() -> None:
    violations: list[str] = []
    for rs_file in sorted((ROOT / "src").rglob("*.rs")):
        prod_code = strip_cfg_test_tail(rs_file.read_text(encoding="utf-8"))
        for literal in FORBIDDEN_PROD_LITERALS:
            if literal in prod_code:
                violations.append(f"{rs_file.relative_to(ROOT)}: found {literal!r}")
    assert not violations, "Personal literals leaked into src/:\n" + "\n".join(violations)


def test_profile_gitignore_and_validation() -> None:
    for ignored_path in ("profiles/local/", "profiles/personal/.env"):
        proc = subprocess.run(
            ["git", "check-ignore", "-q", ignored_path],
            cwd=ROOT,
            text=True,
            capture_output=True,
            check=False,
        )
        assert proc.returncode == 0, f"{ignored_path} must be gitignored: stderr={proc.stderr!r}"

    personal_dir = ROOT / "profiles" / "personal"
    if personal_dir.is_dir():
        val = run_cli("profile", "validate", str(personal_dir))
        assert val.returncode == 0, f"profiles/personal failed validation: {val.stderr!r}"


def main() -> None:
    test_cli_help_and_agent_list()
    test_src_has_no_personal_literals()
    test_profile_gitignore_and_validation()
    print("test-dashboard-cli: ok")


if __name__ == "__main__":
    main()
