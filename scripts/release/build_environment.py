#!/usr/bin/env python3
"""Collect release build-environment metadata for provenance and auditing."""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import subprocess
import sys
import tomllib
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

SCHEMA_VERSION = "1.0"
HASH_CHUNK_SIZE = 65536


def utc_now_iso() -> str:
    """Return the current UTC timestamp in RFC 3339 format."""
    return datetime.now(timezone.utc).isoformat().replace("+00:00", "Z")


def sha256_file(path: Path) -> str:
    """Compute the lowercase hex SHA-256 digest of a file."""
    digest = hashlib.sha256()
    with path.open("rb") as fh:
        for chunk in iter(lambda: fh.read(HASH_CHUNK_SIZE), b""):
            digest.update(chunk)
    return digest.hexdigest()


def artifact_metadata(path: Path) -> dict[str, Any]:
    """Return size and SHA-256 metadata for an existing artifact file."""
    if not path.is_file():
        raise FileNotFoundError(f"Artifact file not found: {path}")
    return {
        "name": path.name,
        "path": path.as_posix(),
        "size_bytes": path.stat().st_size,
        "sha256": sha256_file(path),
    }


def run_version_command(cmd: list[str]) -> str | None:
    """Run a version command and return its first non-empty output line."""
    try:
        completed = subprocess.run(
            cmd,
            check=False,
            capture_output=True,
            text=True,
            timeout=15,
        )
    except (OSError, subprocess.SubprocessError):
        return None
    if completed.returncode != 0:
        return None
    output = (completed.stdout or completed.stderr).strip()
    if not output:
        return None
    return output.splitlines()[0].strip()


def find_cross_config(explicit_path: str | None = None, repo_root: Path | None = None) -> Path | None:
    """Locate Cross.toml / cross.toml if present."""
    if explicit_path:
        path = Path(explicit_path)
        if not path.is_file():
            raise FileNotFoundError(f"Cross config not found: {path}")
        return path
    root = repo_root or Path.cwd()
    for candidate in ("Cross.toml", "cross.toml"):
        path = root / candidate
        if path.is_file():
            return path
    return None


def extract_cross_image(config_path: Path, target: str) -> str | None:
    """Extract the configured container image for a target from Cross.toml."""
    with config_path.open("rb") as fh:
        data = tomllib.load(fh)
    target_table = data.get("target")
    if isinstance(target_table, dict):
        per_target = target_table.get(target)
        if isinstance(per_target, dict) and isinstance(per_target.get("image"), str):
            return per_target["image"]
    build_table = data.get("build")
    if isinstance(build_table, dict) and isinstance(build_table.get("image"), str):
        return build_table["image"]
    return None


def env_or_none(name: str) -> str | None:
    """Return a non-empty environment variable value or None."""
    value = os.environ.get(name)
    return value if value else None


def detect_linker(target: str) -> str | None:
    """Return an explicitly configured Cargo linker for the target if set."""
    normalized = target.upper().replace("-", "_")
    return env_or_none(f"CARGO_TARGET_{normalized}_LINKER")


def prepare_cross(
    target: str,
    output: Path,
    cross_config: str | None = None,
    cross_version: str | None = None,
) -> dict[str, Any]:
    """Capture cross-compilation context before invoking `cross build`."""
    config_path = find_cross_config(cross_config)
    resolved_image = extract_cross_image(config_path, target) if config_path else None
    resolved_version = (
        cross_version if cross_version is not None else run_version_command(["cross", "--version"])
    )

    context: dict[str, Any] = {
        "schema_version": SCHEMA_VERSION,
        "prepared_at": utc_now_iso(),
        "target": target,
        "cross_version": resolved_version,
        "cross_image": resolved_image,
        "cross_config_path": config_path.as_posix() if config_path else None,
    }

    output.parent.mkdir(parents=True, exist_ok=True)
    output.write_text(json.dumps(context, indent=2) + "\n", encoding="utf-8")
    return context


def collect_environment(
    *,
    app_name: str,
    app_version: str,
    bin_name: str,
    target: str,
    builder: str,
    binary_path: Path,
    archive_path: Path,
    output: Path,
    profile: str = "release",
    rustflags: str | None = None,
    locked: bool = True,
    cross_context_path: Path | None = None,
    sbom_path: Path | None = None,
    sbom_format: str = "spdx-json",
) -> dict[str, Any]:
    """Assemble and write the build-environment metadata JSON document."""
    if builder not in ("cargo", "cross"):
        raise ValueError(f"Unsupported builder: {builder!r} (expected 'cargo' or 'cross')")

    cross_version: str | None = None
    cross_image: str | None = None
    cross_config_path: str | None = None

    if cross_context_path is not None:
        if not cross_context_path.is_file():
            raise FileNotFoundError(f"Cross context file not found: {cross_context_path}")
        context = json.loads(cross_context_path.read_text(encoding="utf-8"))
        cross_version = context.get("cross_version")
        cross_image = context.get("cross_image")
        cross_config_path = context.get("cross_config_path")
    elif builder == "cross":
        cross_version = run_version_command(["cross", "--version"])
        config_path = find_cross_config()
        if config_path:
            cross_config_path = config_path.as_posix()
            cross_image = extract_cross_image(config_path, target)

    sbom_entry: dict[str, Any] | None = None
    if sbom_path is not None:
        sbom_entry = artifact_metadata(sbom_path)
        sbom_entry["format"] = sbom_format

    effective_rustflags = rustflags if rustflags is not None else env_or_none("RUSTFLAGS")

    document: dict[str, Any] = {
        "schema_version": SCHEMA_VERSION,
        "generated_at": utc_now_iso(),
        "package": {
            "name": app_name,
            "version": app_version,
            "binary_name": bin_name,
        },
        "build": {
            "target": target,
            "builder": builder,
            "profile": profile,
            "rustflags": effective_rustflags,
            "locked": locked,
            "host_os": platform.system(),
            "host_arch": platform.machine(),
            "runner_os": env_or_none("RUNNER_OS"),
            "runner_arch": env_or_none("RUNNER_ARCH"),
            "ci": {
                "repository": env_or_none("GITHUB_REPOSITORY"),
                "workflow": env_or_none("GITHUB_WORKFLOW"),
                "run_id": env_or_none("GITHUB_RUN_ID"),
                "run_attempt": env_or_none("GITHUB_RUN_ATTEMPT"),
                "commit_sha": env_or_none("GITHUB_SHA"),
                "ref": env_or_none("GITHUB_REF"),
            },
        },
        "toolchain": {
            "rustc_version": run_version_command(["rustc", "--version"]),
            "cargo_version": run_version_command(["cargo", "--version"]),
            "cross_version": cross_version,
            "cross_image": cross_image,
            "cross_config_path": cross_config_path,
            "linker": detect_linker(target),
            "python_version": platform.python_version(),
        },
        "artifacts": {
            "binary": artifact_metadata(binary_path),
            "archive": artifact_metadata(archive_path),
            "sbom": sbom_entry,
        },
    }

    output.parent.mkdir(parents=True, exist_ok=True)
    output.write_text(json.dumps(document, indent=2) + "\n", encoding="utf-8")
    return document


def build_parser() -> argparse.ArgumentParser:
    """Create the CLI argument parser."""
    parser = argparse.ArgumentParser(description=__doc__)
    subparsers = parser.add_subparsers(dest="command", required=True)

    prep = subparsers.add_parser(
        "prepare-cross",
        help="Capture cross version and config metadata before running `cross build`.",
    )
    prep.add_argument("--target", required=True, help="Rust target triple.")
    prep.add_argument(
        "--output",
        type=Path,
        default=Path("_temp/cross-context.json"),
        help="Destination JSON path for captured cross context.",
    )
    prep.add_argument(
        "--cross-config",
        default=None,
        help="Explicit path to Cross.toml / cross.toml.",
    )
    prep.add_argument(
        "--cross-version",
        default=None,
        help="Override detected `cross --version` string.",
    )

    collect = subparsers.add_parser(
        "collect",
        help="Emit <app>-<version>-<target>.build-environment.json after archiving.",
    )
    collect.add_argument("--app-name", required=True, help="Package name from Cargo.toml.")
    collect.add_argument("--app-version", required=True, help="Package version from Cargo.toml.")
    collect.add_argument("--bin-name", required=True, help="Release binary name.")
    collect.add_argument("--target", required=True, help="Rust target triple.")
    collect.add_argument(
        "--builder",
        required=True,
        choices=("cargo", "cross"),
        help="Build tool used.",
    )
    collect.add_argument("--binary-path", type=Path, required=True, help="Path to built binary.")
    collect.add_argument("--archive-path", type=Path, required=True, help="Path to release archive.")
    collect.add_argument("--output", type=Path, required=True, help="Output JSON path.")
    collect.add_argument("--profile", default="release", help="Cargo build profile.")
    collect.add_argument("--rustflags", default=None, help="Explicit RUSTFLAGS override.")
    collect.add_argument(
        "--locked",
        action=argparse.BooleanOptionalAction,
        default=True,
        help="Whether `--locked` was passed to cargo/cross.",
    )
    collect.add_argument(
        "--cross-context",
        type=Path,
        default=None,
        help="Path to JSON written by `prepare-cross`.",
    )
    collect.add_argument(
        "--sbom-path",
        type=Path,
        default=None,
        help="Optional path to generated SPDX SBOM JSON.",
    )
    collect.add_argument(
        "--sbom-format",
        default="spdx-json",
        help="SBOM format identifier (default: spdx-json).",
    )

    return parser


def main(argv: list[str] | None = None) -> int:
    """CLI entry point."""
    args = build_parser().parse_args(argv)
    if args.command == "prepare-cross":
        context = prepare_cross(
            target=args.target,
            output=args.output,
            cross_config=args.cross_config,
            cross_version=args.cross_version,
        )
        print(f"Wrote cross context to {args.output} (target={context['target']})")
        return 0

    if args.command == "collect":
        collect_environment(
            app_name=args.app_name,
            app_version=args.app_version,
            bin_name=args.bin_name,
            target=args.target,
            builder=args.builder,
            binary_path=args.binary_path,
            archive_path=args.archive_path,
            output=args.output,
            profile=args.profile,
            rustflags=args.rustflags,
            locked=args.locked,
            cross_context_path=args.cross_context,
            sbom_path=args.sbom_path,
            sbom_format=args.sbom_format,
        )
        print(f"Wrote build environment metadata to {args.output}")
        return 0

    print(f"ERROR: Unknown command: {args.command}", file=sys.stderr)
    return 1


if __name__ == "__main__":
    raise SystemExit(main())
