#!/usr/bin/env python3
"""Print `MANIFEST_BASE=<url>` for the Forgejo release job's `$GITHUB_ENV`.

Usage: release_base_url.py HOST REPO TAG. Exits 1 with a fixed message, and
prints nothing on stdout, when any argument fails `release_base_url`.
"""

import pathlib
import sys

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))

import update_manifest as um


def main(argv):
    if len(argv) != 3:
        print("usage: release_base_url.py HOST REPO TAG", file=sys.stderr)
        return 2
    try:
        base = um.release_base_url(*argv)
    except um.ManifestError as err:
        print(f"release_base_url: {err}", file=sys.stderr)
        return 1
    print(f"MANIFEST_BASE={base}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
