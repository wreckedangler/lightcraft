"""Prepare a locked, local Cargo override for the fork's macOS updater."""

import argparse
import json
import re
import shutil
import subprocess
from pathlib import Path


ROOT = Path(__file__).resolve().parents[2]
REVISION = "b2d2a1e948c43d95aa769d4f0a06fe6b869edc39"
SOURCE = f"git+https://github.com/storytold/craft-libs?rev={REVISION}#{REVISION}"


def cargo_package(target, extra=()):
    metadata = subprocess.check_output(
        ["cargo", "metadata", "--locked", "--format-version", "1", "--filter-platform", target, *extra],
        cwd=ROOT,
        text=True,
        encoding="utf-8",
    )
    packages = [pkg for pkg in json.loads(metadata)["packages"] if pkg["name"] == "craft-update"]
    if len(packages) != 1:
        raise ValueError("expected one locked craft-update package")
    return packages[0]


def prepare(destination, target):
    package = cargo_package(target)
    if package["source"] != SOURCE:
        raise ValueError("review the fork updater patch for the new craft-update revision")
    source = Path(package["manifest_path"]).parent
    workspace = (source.parents[1] / "Cargo.toml").read_text(encoding="utf-8")
    workspace, count = re.subn(
        r'^members\s*=\s*\["crates/\*"\]$', 'members = ["crates/update"]', workspace, count=1, flags=re.M
    )
    if count != 1:
        raise ValueError("unexpected craft-libs workspace manifest")

    destination.mkdir(parents=True)
    crate = destination / "crates" / "update"
    shutil.copytree(source, crate)
    (destination / "Cargo.toml").write_text(workspace, encoding="utf-8")
    patch = Path(__file__).with_name("fork-updater.patch")
    subprocess.run(["git", "apply", str(patch)], cwd=destination, check=True)

    config = destination / "cargo-fork-updater.toml"
    config.write_text(f"paths = [{json.dumps(crate.as_posix())}]\n", encoding="utf-8")
    locked = cargo_package(target, ["--config", str(config)])
    if Path(locked["manifest_path"]).resolve() != (crate / "Cargo.toml").resolve():
        raise ValueError("Cargo did not select the patched updater")
    return config


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("destination", type=Path, help="a new directory outside the working checkout")
    parser.add_argument("--target", default="aarch64-apple-darwin")
    args = parser.parse_args()
    print(prepare(args.destination.resolve(), args.target))
