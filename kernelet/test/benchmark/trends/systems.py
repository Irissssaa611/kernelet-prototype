# SPDX-License-Identifier: MPL-2.0
"""Systems measured by the benchmark collector and displayed in the dashboard."""

SYSTEMS = ("kernelet", "asterinas", "linux", "gvisor")


if __name__ == "__main__":
    import argparse

    argparse.ArgumentParser(description=__doc__).parse_args()
    print(*SYSTEMS, sep="\n")
