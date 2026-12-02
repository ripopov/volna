"""Build a desktop release archive for the current host."""

import argparse
import platform
import plistlib
import shutil
import subprocess
import sys
import tempfile
import tomllib
from pathlib import Path

from package_native import ROOT

TARGETS = {
    ("Linux", "x86_64"): "linux-x86_64",
    ("Windows", "amd64"): "windows-x86_64",
    ("Darwin", "arm64"): "macos-arm64",
}


def archive_macos(package, output, version):
    app = package.parent / "Volna.app"
    contents = app / "Contents"
    executables = contents / "MacOS"
    resources = contents / "Resources"
    executables.mkdir(parents=True)
    resources.mkdir()
    for name in ("volna", "vtr"):
        (package / name).rename(executables / name)
    (package / "notices").rename(resources / "notices")
    shutil.copyfile(ROOT / "volna/assets/app-icon/volna.icns", resources / "volna.icns")
    with (contents / "Info.plist").open("wb") as file:
        plistlib.dump(
            {
                "CFBundleIdentifier": "io.github.ripopov.volna",
                "CFBundleName": "Volna",
                "CFBundleExecutable": "volna",
                "CFBundleIconFile": "volna.icns",
                "CFBundlePackageType": "APPL",
                "CFBundleShortVersionString": version,
                "CFBundleVersion": version,
                "NSHighResolutionCapable": True,
            },
            file,
        )
    subprocess.run(
        ["codesign", "--force", "--sign", "-", executables / "vtr"], check=True
    )
    subprocess.run(["codesign", "--force", "--sign", "-", app], check=True)
    subprocess.run(["codesign", "--verify", "--deep", "--strict", app], check=True)
    subprocess.run(["ditto", "-c", "-k", "--keepParent", app, output], check=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--tag", required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()

    with (ROOT / "Cargo.toml").open("rb") as file:
        version = tomllib.load(file)["workspace"]["package"]["version"]
    if args.tag != f"v{version}":
        parser.error(f"tag {args.tag!r} must match the workspace version v{version}")

    system = platform.system()
    machine = platform.machine().lower()
    target = TARGETS.get((system, machine))
    if target is None:
        parser.error(f"unsupported release platform: {system} {machine}")

    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="volna-release-", dir=output) as temporary:
        staging = Path(temporary)
        package = staging / "volna"
        subprocess.run(
            [sys.executable, ROOT / "volna/package_native.py", "--output", package],
            check=True,
        )
        archive_stem = f"volna-{version}-{target}"
        if system == "Darwin":
            archive = staging / f"{archive_stem}.zip"
            archive_macos(package, archive, version)
        else:
            archive_format = "gztar" if system == "Linux" else "zip"
            archive = Path(
                shutil.make_archive(
                    staging / archive_stem, archive_format, staging, "volna"
                )
            )
        destination = output / archive.name
        archive.replace(destination)
    print(destination)


if __name__ == "__main__":
    main()
