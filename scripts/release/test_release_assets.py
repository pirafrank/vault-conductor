"""Unit tests for release metadata collection and asset finalization scripts."""

from __future__ import annotations

import hashlib
import json
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

import build_environment  # noqa: E402
import finalize_assets  # noqa: E402


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


class BuildEnvironmentTests(unittest.TestCase):
    def test_prepare_cross_reads_target_image(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            cross_toml = tmp_path / "Cross.toml"
            cross_toml.write_text(
                "[target.x86_64-unknown-linux-gnu]\n"
                'image = "ghcr.io/cross-rs/x86_64-unknown-linux-gnu:0.2.5"\n',
                encoding="utf-8",
            )
            out = tmp_path / "ctx" / "cross.json"
            context = build_environment.prepare_cross(
                target="x86_64-unknown-linux-gnu",
                output=out,
                cross_config=str(cross_toml),
                cross_version="cross 0.2.5",
            )
            self.assertTrue(out.is_file())
            self.assertEqual(context["target"], "x86_64-unknown-linux-gnu")
            self.assertEqual(context["cross_version"], "cross 0.2.5")
            self.assertEqual(
                context["cross_image"],
                "ghcr.io/cross-rs/x86_64-unknown-linux-gnu:0.2.5",
            )
            self.assertEqual(context["cross_config_path"], cross_toml.as_posix())

    def test_collect_cargo_without_sbom(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            binary = tmp_path / "vault-conductor"
            archive = tmp_path / "vault-conductor-0.3.1-x86_64-unknown-linux-musl.tar.gz"
            output = tmp_path / "out.build-environment.json"
            binary.write_bytes(b"fake-bin")
            archive.write_bytes(b"fake-archive")

            doc = build_environment.collect_environment(
                app_name="vault-conductor",
                app_version="0.3.1",
                bin_name="vault-conductor",
                target="x86_64-unknown-linux-musl",
                builder="cargo",
                binary_path=binary,
                archive_path=archive,
                output=output,
                rustflags='-D warnings --cfg=curve25519_dalek_backend="serial"',
            )
            self.assertEqual(doc["schema_version"], "1.0")
            self.assertEqual(doc["package"]["name"], "vault-conductor")
            self.assertEqual(doc["build"]["builder"], "cargo")
            self.assertTrue(doc["build"]["locked"])
            self.assertEqual(doc["artifacts"]["binary"]["sha256"], sha256_bytes(b"fake-bin"))
            self.assertEqual(doc["artifacts"]["archive"]["size_bytes"], len(b"fake-archive"))
            self.assertIsNone(doc["artifacts"]["sbom"])
            self.assertEqual(json.loads(output.read_text(encoding="utf-8")), doc)

    def test_collect_cross_with_context_and_sbom(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            binary = tmp_path / "vault-conductor"
            archive = tmp_path / "vault-conductor-0.3.1-x86_64-unknown-linux-gnu.tar.gz"
            sbom = tmp_path / "vault-conductor-0.3.1-x86_64-unknown-linux-gnu.spdx.json"
            ctx = tmp_path / "cross-context.json"
            output = tmp_path / "out.build-environment.json"

            binary.write_bytes(b"bin")
            archive.write_bytes(b"arch")
            sbom.write_bytes(b'{"spdxVersion":"SPDX-2.3"}\n')
            ctx.write_text(
                json.dumps(
                    {
                        "cross_version": "cross 0.2.5",
                        "cross_image": "ghcr.io/cross-rs/custom:1",
                        "cross_config_path": "Cross.toml",
                    }
                ),
                encoding="utf-8",
            )

            doc = build_environment.collect_environment(
                app_name="vault-conductor",
                app_version="0.3.1",
                bin_name="vault-conductor",
                target="x86_64-unknown-linux-gnu",
                builder="cross",
                binary_path=binary,
                archive_path=archive,
                output=output,
                cross_context_path=ctx,
                sbom_path=sbom,
            )
            self.assertEqual(doc["toolchain"]["cross_version"], "cross 0.2.5")
            self.assertEqual(doc["toolchain"]["cross_image"], "ghcr.io/cross-rs/custom:1")
            self.assertEqual(doc["artifacts"]["sbom"]["format"], "spdx-json")
            self.assertEqual(
                doc["artifacts"]["sbom"]["sha256"],
                sha256_bytes(b'{"spdxVersion":"SPDX-2.3"}\n'),
            )

    def test_collect_missing_binary_raises(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            archive = tmp_path / "app.tar.gz"
            archive.write_bytes(b"arch")
            with self.assertRaises(FileNotFoundError):
                build_environment.collect_environment(
                    app_name="vault-conductor",
                    app_version="0.3.1",
                    bin_name="vault-conductor",
                    target="x86_64-unknown-linux-musl",
                    builder="cargo",
                    binary_path=tmp_path / "missing",
                    archive_path=archive,
                    output=tmp_path / "out.json",
                )

    def test_collect_matches_schema_if_jsonschema_installed(self) -> None:
        try:
            from jsonschema import Draft202012Validator, FormatChecker
        except ImportError:
            self.skipTest("jsonschema not installed")

        schema_path = SCRIPT_DIR / "build-environment.schema.json"
        schema = json.loads(schema_path.read_text(encoding="utf-8"))
        validator = Draft202012Validator(schema, format_checker=FormatChecker())

        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            binary = tmp_path / "vault-conductor"
            archive = tmp_path / "app.tar.gz"
            binary.write_bytes(b"bin")
            archive.write_bytes(b"arch")
            doc = build_environment.collect_environment(
                app_name="vault-conductor",
                app_version="0.3.1",
                bin_name="vault-conductor",
                target="x86_64-unknown-linux-musl",
                builder="cargo",
                binary_path=binary,
                archive_path=archive,
                output=tmp_path / "out.json",
            )
            validator.validate(doc)


class FinalizeAssetsTests(unittest.TestCase):
    def _create_target_assets(
        self,
        root: Path,
        *,
        name: str = "vault-conductor",
        version: str = "0.3.1",
        target: str = "x86_64-unknown-linux-musl",
        archive_bytes: bytes = b"archive-content",
        include_sbom: bool = True,
        record_sha256: str | None = None,
        record_size: int | None = None,
    ) -> dict[str, bytes]:
        ext = ".zip" if "windows" in target else ".tar.gz"
        base = f"{name}-{version}-{target}"
        arch_name = f"{base}{ext}"
        sbom_name = f"{base}.spdx.json"
        env_name = f"{base}.build-environment.json"

        a_dir = root / f"archive-{target}"
        b_dir = root / f"meta-{target}"
        a_dir.mkdir(parents=True, exist_ok=True)
        b_dir.mkdir(parents=True, exist_ok=True)

        (a_dir / arch_name).write_bytes(archive_bytes)
        files = {arch_name: archive_bytes}

        if include_sbom:
            sbom_bytes = b'{"spdxVersion":"SPDX-2.3"}\n'
            (b_dir / sbom_name).write_bytes(sbom_bytes)
            files[sbom_name] = sbom_bytes

        record = {
            "schema_version": "1.0",
            "artifacts": {
                "binary": {
                    "name": name,
                    "path": f"target/{target}/release/{name}",
                    "size_bytes": len(archive_bytes),
                    "sha256": sha256_bytes(archive_bytes),
                },
                "archive": {
                    "name": arch_name,
                    "path": arch_name,
                    "sha256": (
                        record_sha256 if record_sha256 is not None else sha256_bytes(archive_bytes)
                    ),
                    "size_bytes": record_size if record_size is not None else len(archive_bytes),
                },
                "sbom": None,
            },
        }
        env_bytes = json.dumps(record).encode("utf-8")
        (b_dir / env_name).write_bytes(env_bytes)
        files[env_name] = env_bytes
        return files

    def test_finalize_assembles_and_writes_sorted_manifest(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            in_dir = tmp_path / "in"
            out_dir = tmp_path / "out"
            matrix = {
                "include": [
                    {"target": "x86_64-unknown-linux-musl"},
                    {"target": "x86_64-pc-windows-msvc"},
                ]
            }
            expected_files = {}
            expected_files.update(
                self._create_target_assets(
                    in_dir,
                    target="x86_64-unknown-linux-musl",
                    archive_bytes=b"linux-archive",
                )
            )
            expected_files.update(
                self._create_target_assets(
                    in_dir,
                    target="x86_64-pc-windows-msvc",
                    archive_bytes=b"windows-archive",
                )
            )

            finalize_assets.finalize(in_dir, out_dir, "vault-conductor", "0.3.1", matrix)

            manifest = out_dir / "vault-conductor-0.3.1-checksums.txt"
            lines = manifest.read_text(encoding="utf-8").strip().splitlines()
            expected = [
                f"{sha256_bytes(expected_files[filename])}  {filename}"
                for filename in sorted(expected_files)
            ]
            self.assertEqual(lines, expected)

    def test_finalize_rejects_missing_sbom(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            in_dir = tmp_path / "in"
            out_dir = tmp_path / "out"
            matrix = {"include": [{"target": "x86_64-unknown-linux-musl"}]}
            self._create_target_assets(in_dir, include_sbom=False)

            with self.assertRaisesRegex(ValueError, "missing="):
                finalize_assets.finalize(in_dir, out_dir, "vault-conductor", "0.3.1", matrix)

    def test_finalize_rejects_unexpected_extra_file(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            in_dir = tmp_path / "in"
            out_dir = tmp_path / "out"
            matrix = {"include": [{"target": "x86_64-unknown-linux-musl"}]}
            self._create_target_assets(in_dir)
            (in_dir / "extra.sha256").write_text("unexpected\n", encoding="utf-8")

            with self.assertRaisesRegex(ValueError, "unexpected="):
                finalize_assets.finalize(in_dir, out_dir, "vault-conductor", "0.3.1", matrix)

    def test_finalize_rejects_duplicate_basename(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            in_dir = tmp_path / "in"
            out_dir = tmp_path / "out"
            matrix = {"include": [{"target": "x86_64-unknown-linux-musl"}]}
            self._create_target_assets(in_dir)
            dup_dir = in_dir / "duplicate"
            dup_dir.mkdir()
            arch_name = "vault-conductor-0.3.1-x86_64-unknown-linux-musl.tar.gz"
            (dup_dir / arch_name).write_bytes(b"archive-content")

            with self.assertRaisesRegex(ValueError, "unique"):
                finalize_assets.finalize(in_dir, out_dir, "vault-conductor", "0.3.1", matrix)

    def test_finalize_rejects_existing_destination_dir(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            in_dir = tmp_path / "in"
            out_dir = tmp_path / "out"
            out_dir.mkdir()
            matrix = {"include": [{"target": "x86_64-unknown-linux-musl"}]}
            self._create_target_assets(in_dir)

            with self.assertRaises(FileExistsError):
                finalize_assets.finalize(in_dir, out_dir, "vault-conductor", "0.3.1", matrix)

    def test_finalize_rejects_modified_archive(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            in_dir = tmp_path / "in"
            out_dir = tmp_path / "out"
            matrix = {"include": [{"target": "x86_64-unknown-linux-musl"}]}
            self._create_target_assets(in_dir, record_sha256="0" * 64)

            with self.assertRaisesRegex(ValueError, "Build record does not match archive"):
                finalize_assets.finalize(in_dir, out_dir, "vault-conductor", "0.3.1", matrix)


if __name__ == "__main__":
    unittest.main()
