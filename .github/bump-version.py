"""Update the product version in both Cargo files and print the new version."""
import argparse
import re
import tomllib
from pathlib import Path

parser = argparse.ArgumentParser()
parser.add_argument("part", choices=("major", "minor", "patch"))
parser.add_argument("--expected", help="require this version on develop after publication")
args = parser.parse_args()

manifest = Path("rust/Cargo.toml")
lockfile = Path("rust/Cargo.lock")
toml = manifest.read_text(encoding="utf-8")
lock = lockfile.read_text(encoding="utf-8")
current = tomllib.loads(toml)["package"]["version"]
if args.expected and current != args.expected:
    raise SystemExit(f"develop is at {current}, expected {args.expected}; refusing to overwrite it")

major, minor, patch = map(int, current.split("."))
versions = {
    "major": f"{major + 1}.0.0",
    "minor": f"{major}.{minor + 1}.0",
    "patch": f"{major}.{minor}.{patch + 1}",
}
new = versions[args.part]


def replace_version(text, header):
    pattern = rf'(?m)^({re.escape(header)}\nversion = "){re.escape(current)}"$'
    updated, count = re.subn(pattern, rf'\g<1>{new}"', text)
    if count != 1:
        raise SystemExit(f"expected exactly one {current} version after {header}")
    return updated


name = 'name = "browser-terminal"'
toml = replace_version(toml, "[package]\n" + name)
lock = replace_version(lock, "[[package]]\n" + name)
manifest.write_text(toml, encoding="utf-8")
lockfile.write_text(lock, encoding="utf-8")
print(new)
