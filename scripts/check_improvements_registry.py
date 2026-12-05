#!/usr/bin/env python3
"""Check improvement accounting; this infrastructure never adds accepted IDs."""
import json
import re
import subprocess
from pathlib import Path


def evidence_ids(evidence):
    """Read IDs from the acceptance formats used by historical batches."""
    for field in ('accepted_ids', 'ids', 'accepted', 'improvements'):
        records = evidence.get(field)
        if isinstance(records, list):
            return {
                record if isinstance(record, str) else record['id']
                for record in records
            }
    for field in ('improvement_id', 'id'):
        if field in evidence:
            return {evidence[field]}
    return set()


def main():
    root = Path(__file__).resolve().parents[1]
    directory = root / 'docs/improvements'
    registry = json.loads((directory / 'registry.json').read_text())
    historical = registry.get('historical_paths', {})
    historical_paths = set(historical.get('paths', []))
    if historical_paths:
        revision = historical['revision']
        assert re.fullmatch(r'[0-9a-f]{40}', revision), 'expected an immutable Git revision'
        tree = subprocess.check_output(
            ['git', 'ls-tree', '-r', '-z', revision], cwd=root
        )
        blobs = {
            name
            for item in tree.split(b'\0') if item
            for metadata, name in [item.split(b'\t', 1)]
            if metadata.startswith((b'100644 blob ', b'100755 blob '))
        }
        assert {path.encode() for path in historical_paths} <= blobs, (
            'historical references must name regular files in the pinned tree'
        )
    entries = registry['entries']
    expected_ids = [f'FVID-{number:04d}' for number in range(1, len(entries)+1)]
    assert [entry['id'] for entry in entries] == expected_ids, 'IDs must be unique and sequential'
    accepted = [entry for entry in entries if entry['status'] == 'accepted']
    assert registry['accepted_count'] == len(accepted), 'accepted_count disagrees with accepted entries'
    assert len(accepted) <= registry['target'], 'accepted count exceeds the goal'
    assert registry['next_id'] == f'FVID-{len(entries)+1:04d}', 'next_id must name the next unused ID'
    for entry in entries:
        assert entry['status'] in ('accepted', 'pending'), f"unknown status: {entry['id']}"
        for field in ('before', 'result', 'title'):
            assert isinstance(entry[field], str) and entry[field].strip(), f"missing {field}: {entry['id']}"
        for field in ('source', 'regression'):
            path = (root / entry[field]).resolve()
            archived = (
                field == 'source'
                and entry['status'] == 'accepted'
                and entry[field] in historical_paths
            )
            assert path.is_relative_to(root) and (path.is_file() or archived), (
                f"missing {field}: {entry['id']}"
            )
        if entry['status'] == 'accepted':
            path = (directory / entry['validation']).resolve()
            assert path.is_relative_to(directory) and path.is_file(), f"missing acceptance evidence: {entry['id']}"
            evidence = json.loads(path.read_text())
            assert entry['id'] in evidence_ids(evidence), f"ID absent from acceptance evidence: {entry['id']}"
            assert evidence.get('status', 'accepted') == 'accepted', f"evidence still pending: {entry['id']}"
    print(f"{len(accepted)} / {registry['target']} accepted; {len(entries)-len(accepted)} pending; accounting valid")


if __name__ == '__main__':
    main()
