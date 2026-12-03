"""Read the build version."""
import argparse
import os
import re
import sys


def version():
    value = os.environ.get("SOFTSCREEN_VERSION", "0.0.0")
    if not re.fullmatch(r"(0|[1-9][0-9]*)(\.(0|[1-9][0-9]*)){2}", value):
        sys.exit("SOFTSCREEN_VERSION must be MAJOR.MINOR.PATCH without a v prefix")
    return value


def android_version_code(release):
    major, minor, patch = release.split(".")
    if len(minor) > 3 or len(patch) > 3:
        sys.exit("Android minor and patch versions must be at most 999")
    if len(major) <= 4:
        code = int(major) * 1_000_000 + int(minor) * 1_000 + int(patch)
        if code <= 2_100_000_000:
            return max(1, code)
    sys.exit("Android versionCode must be at most 2100000000")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--android-code", action="store_true")
    args = parser.parse_args()
    release = version()
    print(android_version_code(release) if args.android_code else release)
