#!/usr/bin/env python3
"""Validate scripts/release-manifest.txt completeness and runtime script coverage."""
from pathlib import Path
import re

REPO = Path(__file__).resolve().parent.parent
MANIFEST_PATH = REPO / 'scripts' / 'release-manifest.txt'

# Non-runtime / compile-time / dev-only script references that intentionally live outside release tarballs.
IGNORE_REFS = {
    'scripts/fixtures/fake-agent.py',
    'scripts/generate-voice-assets.sh',
}

SCRIPT_REF_RE = re.compile(r'scripts/[A-Za-z0-9_./-]+\.(?:sh|py|m|cc|txt)')


def load_manifest() -> list[str]:
    assert MANIFEST_PATH.is_file(), f'missing {MANIFEST_PATH}'
    entries = []
    for raw in MANIFEST_PATH.read_text().splitlines():
        line = raw.strip()
        if not line or line.startswith('#'):
            continue
        entries.append(line)
    return entries


def main():
    entries = load_manifest()
    assert entries, 'release-manifest.txt is empty'

    # 1. No duplicates & every file exists
    seen = set()
    dups = []
    missing = []
    for rel in entries:
        if rel in seen:
            dups.append(rel)
        seen.add(rel)
        if not (REPO / rel).is_file():
            missing.append(rel)
    assert not dups, f'duplicate entries in release-manifest.txt: {dups}'
    assert not missing, f'missing files in release-manifest.txt: {missing}'

    # 2. All shared libs and plugins must be packaged
    for subdir in ('scripts/lib', 'scripts/plugins'):
        for path in sorted((REPO / subdir).glob('*.sh')):
            rel = path.relative_to(REPO).as_posix()
            assert rel in seen, f'{rel} is not listed in release-manifest.txt'

    # 3. Static scan of runtime references across src/ and operational entrypoints
    scan_files = list((REPO / 'src').rglob('*.rs')) + [
        REPO / 'scripts' / 'service.sh',
        REPO / 'scripts' / 'boot-start.sh',
        REPO / 'scripts' / 'auto-deploy.py',
        REPO / 'scripts' / 'mrli.sh',
    ]
    uncovered = {}
    for file_path in scan_files:
        text = file_path.read_text(errors='ignore')
        for match in SCRIPT_REF_RE.findall(text):
            if match in IGNORE_REFS:
                continue
            if match not in seen:
                uncovered.setdefault(match, []).append(file_path.relative_to(REPO).as_posix())

    assert not uncovered, f'runtime scripts referenced in code but missing from release-manifest.txt: {uncovered}'
    print(f'PASS: release-manifest.txt validated ({len(entries)} files, 0 duplicates, 100% runtime coverage)')


if __name__ == '__main__':
    main()
