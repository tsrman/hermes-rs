"""Build and package a native CLI release archive and its SHA-256 checksum."""

import argparse
import gzip
import hashlib
import json
import os
import shutil
import subprocess
import tarfile
import zipfile
from pathlib import Path

TARGETS = (
    "x86_64-unknown-linux-gnu",
    "x86_64-unknown-linux-musl",
    "aarch64-unknown-linux-gnu",
    "aarch64-unknown-linux-musl",
    "aarch64-apple-darwin",
    "x86_64-apple-darwin",
    "x86_64-pc-windows-msvc",
)


def checksum(archive):
    with archive.open("rb") as source:
        digest = hashlib.file_digest(source, "sha256").hexdigest()
    return f"{digest}  {archive.name}\n"


LICENSE = Path(__file__).resolve().parent.parent / "LICENSE"


def archive_binary(binary, archive):
    if archive.suffix == ".zip":
        # Output paths and source mtimes are excluded from both archive formats.
        info = zipfile.ZipInfo(binary.name)
        info.compress_type = zipfile.ZIP_DEFLATED
        with zipfile.ZipFile(archive, "w") as package:
            with binary.open("rb") as source, package.open(info, "w") as target:
                shutil.copyfileobj(source, target)
            info = zipfile.ZipInfo("LICENSE")
            info.compress_type = zipfile.ZIP_DEFLATED
            package.writestr(info, LICENSE.read_bytes())
    else:
        entry = tarfile.TarInfo(binary.name)
        entry.size = binary.stat().st_size
        entry.mode = 0o755
        with archive.open("wb") as raw, gzip.GzipFile(filename="", mode="wb", fileobj=raw, mtime=0) as compressed:
            with binary.open("rb") as source, tarfile.open(fileobj=compressed, mode="w") as package:
                package.addfile(entry, source)
                entry = tarfile.TarInfo("LICENSE")
                entry.size = LICENSE.stat().st_size
                entry.mode = 0o644
                with LICENSE.open("rb") as text:
                    package.addfile(entry, text)


def package(target, output, embedded_python=False):
    if embedded_python and "-linux-" not in target:
        raise SystemExit("--embedded-python is only supported for Linux release targets")
    metadata = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"],
        encoding="utf-8",
    ))
    version = next(package["version"] for package in metadata["packages"] if package["name"] == "hermes-cli")
    if os.environ.get("GITHUB_REF_TYPE") == "tag":
        tag = os.environ.get("GITHUB_REF_NAME")
        if tag != f"v{version}":
            raise SystemExit(f"Expected tag v{version} for hermes-cli, got {tag}")

    windows = target.endswith("-msvc")
    build_env = os.environ.copy()
    if target.endswith("-musl"):
        compiler = f"CC_{target.replace('-', '_')}"
        linker = f"CARGO_TARGET_{target.upper().replace('-', '_')}_LINKER"
        build_env.setdefault(compiler, "musl-gcc")
        build_env.setdefault(linker, "musl-gcc")
    if windows:
        build_env.setdefault("CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS", "-C target-feature=+crt-static")
    build_cmd = ["cargo", "build", "--release", "--locked", "-p", "hermes-cli", "--target", target]
    if embedded_python:
        build_cmd += ["--features", "embedded-python"]
    subprocess.run(build_cmd, env=build_env, check=True)
    executable = "hsr.exe" if windows else "hsr"
    binary = Path(metadata["target_directory"]) / target / "release" / executable
    if windows and os.environ.get("WINDOWS_CERT_PFX_B64"):
        repo_root = Path(__file__).resolve().parent.parent
        sign_script = repo_root / ".github" / "scripts" / "sign-windows.ps1"
        subprocess.run(
            ["pwsh", "-NoProfile", "-File", str(sign_script), str(binary)],
            check=True,
        )
    output.mkdir(parents=True, exist_ok=True)
    extension = "zip" if windows else "tar.gz"
    suffix = "-embedded" if embedded_python else ""
    archive = output / f"hsr-{version}-{target}{suffix}.{extension}"
    archive_binary(binary, archive)
    archive.with_name(archive.name + ".sha256").write_text(checksum(archive), encoding="ascii", newline="\n")
    print(archive)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("target", choices=TARGETS)
    parser.add_argument("output", type=Path)
    parser.add_argument(
        "--embedded-python",
        action="store_true",
        help="Build Linux archive with --features embedded-python (-embedded.tar.gz)",
    )
    args = parser.parse_args()
    package(args.target, args.output, embedded_python=args.embedded_python)


if __name__ == "__main__":
    main()
