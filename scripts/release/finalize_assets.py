#!/usr/bin/env python3
"""Flatten release artifacts, verify sidecar checksums, and emit a unified SHA-256 manifest."""

from __future__ import annotations

import argparse
import hashlib
import shutil
import sys
from pathlib import Path

HASH_CHUNK_SIZE = 65536
ARCHIVE_SUFFIXES = (".tar.gz", ".zip")
EXCLUDED_SUFFIXES = (".sha256", ".sigstore.json", ".sig", ".pem")


def sha256_file(path: Path) -> str:
    """Compute the lowercase hex SHA-256 digest of a file."""
    digest = hashlib.sha256()
    with path.open("rb") as fh:
        for chunk in iter(lambda: fh.read(HASH_CHUNK_SIZE), b""):
            digest.update(chunk)
    return digest.hexdigest()


def parse_checksum_line(line: str, source: Path) -> tuple[str, str]:
    """Parse a standard `sha256sum` / `shasum -a 256` line."""
    stripped = line.strip()
    parts = stripped.split(maxsplit=1)
    if len(parts) != 2:
        raise ValueError(f"Malformed checksum line in {source}: {line!r}")
    expected_hash, raw_filename = parts
    filename = raw_filename.lstrip("*").strip()
    if len(expected_hash) != 64 or any(ch not in "0123456789abcdefABCDEF" for ch in expected_hash):
        raise ValueError(f"Invalid SHA-256 digest in {source}: {expected_hash!r}")
    return expected_hash.lower(), Path(filename).name


def verify_sidecar_checksums(assets_dir: Path) -> int:
    """Verify every `*.sha256` sidecar file in `assets_dir` against its target asset."""
    verified = 0
    for sidecar in sorted(assets_dir.glob("*.sha256")):
        lines = [
            line for line in sidecar.read_text(encoding="utf-8").splitlines() if line.strip()
        ]
        if not lines:
            raise ValueError(f"Empty checksum sidecar file: {sidecar}")
        for line in lines:
            expected_hash, target_name = parse_checksum_line(line, sidecar)
            target_path = assets_dir / target_name
            if not target_path.is_file():
                raise FileNotFoundError(
                    f"Checksum sidecar {sidecar.name} references missing file: {target_name}"
                )
            actual_hash = sha256_file(target_path)
            if actual_hash != expected_hash:
                raise ValueError(
                    f"Checksum mismatch for {target_name}: "
                    f"expected {expected_hash}, got {actual_hash}"
                )
            verified += 1
    return verified


def is_archive(filename: str) -> bool:
    """Return True if filename matches a supported release archive extension."""
    return any(filename.endswith(suffix) for suffix in ARCHIVE_SUFFIXES)


def is_manifest_subject(filename: str, manifest_name: str) -> bool:
    """Return True if a file in the output directory should be listed in the checksum manifest."""
    if filename == manifest_name:
        return False
    return not any(filename.endswith(suffix) for suffix in EXCLUDED_SUFFIXES)


def finalize_assets(
    *,
    input_dir: Path,
    output_dir: Path,
    app_name: str,
    app_version: str,
    checksum_filename: str | None = None,
    verify: bool = True,
) -> Path:
    """Collect release files into `output_dir`, verify sidecars, and write the checksum manifest."""
    if not input_dir.is_dir():
        raise FileNotFoundError(f"Input directory not found: {input_dir}")

    manifest_name = checksum_filename or f"{app_name}-{app_version}-checksums.txt"

    resolved_input_dir = input_dir.resolve()
    resolved_output_dir = output_dir.resolve()
    if (
        resolved_output_dir == resolved_input_dir
        or resolved_output_dir in resolved_input_dir.parents
    ):
        raise ValueError(
            "Output directory must not be the same as or contain input directory: "
            f"input={input_dir}, output={output_dir}"
        )

    if output_dir.exists():
        shutil.rmtree(output_dir)
    output_dir.mkdir(parents=True, exist_ok=True)

    copied: dict[str, Path] = {}
    for src in sorted(path for path in input_dir.rglob("*") if path.is_file()):
        dest = output_dir / src.name
        if src.name in copied:
            if sha256_file(dest) != sha256_file(src):
                raise ValueError(
                    f"Duplicate release asset with conflicting contents: {src.name} ({src})"
                )
            continue
        shutil.copy2(src, dest)
        copied[src.name] = dest

    if not copied:
        raise ValueError(f"No release assets found in {input_dir}")

    if not any(is_archive(name) for name in copied):
        raise ValueError(f"No release archives ({', '.join(ARCHIVE_SUFFIXES)}) found in {input_dir}")

    manifest_path = output_dir / manifest_name
    if manifest_path.resolve() in {path.resolve() for path in copied.values()}:
        raise ValueError(
            f"Checksum manifest filename conflicts with collected release asset: {manifest_name}"
        )

    if verify:
        verify_sidecar_checksums(output_dir)

    manifest_entries: list[str] = []
    for filename in sorted(copied):
        if not is_manifest_subject(filename, manifest_name):
            continue
        digest = sha256_file(output_dir / filename)
        manifest_entries.append(f"{digest}  {filename}")

    if not manifest_entries:
        raise ValueError("No eligible files found to include in checksum manifest")

    manifest_path.write_text("\n".join(manifest_entries) + "\n", encoding="utf-8")
    return manifest_path


def build_parser() -> argparse.ArgumentParser:
    """Create the CLI argument parser."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--input-dir",
        type=Path,
        required=True,
        help="Directory containing downloaded workflow artifacts.",
    )
    parser.add_argument(
        "--output-dir",
        type=Path,
        required=True,
        help="Flat output directory for finalized release assets.",
    )
    parser.add_argument("--app-name", required=True, help="Package name from Cargo.toml.")
    parser.add_argument("--app-version", required=True, help="Package version from Cargo.toml.")
    parser.add_argument(
        "--checksum-file",
        default=None,
        help="Override checksum manifest filename (default: <app>-<version>-checksums.txt).",
    )
    parser.add_argument(
        "--verify",
        action=argparse.BooleanOptionalAction,
        default=True,
        help="Verify per-archive .sha256 sidecar files before writing the manifest.",
    )
    return parser


def main(argv: list[str] | None = None) -> int:
    """CLI entry point."""
    args = build_parser().parse_args(argv)
    try:
        manifest_path = finalize_assets(
            input_dir=args.input_dir,
            output_dir=args.output_dir,
            app_name=args.app_name,
            app_version=args.app_version,
            checksum_filename=args.checksum_file,
            verify=args.verify,
        )
    except (FileNotFoundError, ValueError) as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 1

    print(f"Finalized release assets in {args.output_dir}")
    print(f"Wrote checksum manifest: {manifest_path}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
