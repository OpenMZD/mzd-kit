# SPDX-License-Identifier: GPL-3.0-or-later
"""CLI entrypoint for deterministic consumer USB stick verifier test fixtures."""

import sys

from verify_stick.fixtures.builders import snapshot_tree_sha256
from verify_stick.fixtures.cases_core import generate_core_fixtures
from verify_stick.fixtures.cases_two_stage_mesa import generate_two_stage_and_mesa_fixtures


def main():
    if len(sys.argv) < 2:
        print("usage: python3 -B -m verify_stick.fixtures <generate|snapshot> ...", file=sys.stderr)
        sys.exit(2)
    cmd = sys.argv[1]
    if cmd == "generate":
        if len(sys.argv) != 4:
            print("usage: generate <TMP_ROOT> <REPO_DIR>", file=sys.stderr)
            sys.exit(2)
        root, repo_dir = sys.argv[2], sys.argv[3]
        generate_core_fixtures(root, repo_dir)
        generate_two_stage_and_mesa_fixtures(root)
    elif cmd == "snapshot":
        if len(sys.argv) != 3:
            print("usage: snapshot <DIR>", file=sys.stderr)
            sys.exit(2)
        print(snapshot_tree_sha256(sys.argv[2]))
    else:
        print(f"unknown command: {cmd}", file=sys.stderr)
        sys.exit(2)


if __name__ == "__main__":
    main()
