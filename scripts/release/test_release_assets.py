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
    def test_finalize_assets_flattens_verifies_and_writes_manifest(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            in_dir = tmp_path / "in"
            out_dir = tmp_path / "out"
            a_dir = in_dir / "archive-1"
            b_dir = in_dir / "meta-1"
            a_dir.mkdir(parents=True)
            b_dir.mkdir(parents=True)

            arch_name = "vault-conductor-0.3.1-x86_64-unknown-linux-musl.tar.gz"
            arch_bytes = b"archive-content"
            (a_dir / arch_name).write_bytes(arch_bytes)
            (a_dir / f"{arch_name}.sha256").write_text(
                f"{sha256_bytes(arch_bytes)}  {arch_name}\n",
                encoding="utf-8",
            )
            sbom_name = "vault-conductor-0.3.1-x86_64-unknown-linux-musl.spdx.json"
            sbom_bytes = b'{"spdxVersion":"SPDX-2.3"}\n'
            (b_dir / sbom_name).write_bytes(sbom_bytes)
            env_name = "vault-conductor-0.3.1-x86_64-unknown-linux-musl.build-environment.json"
            env_bytes = b'{"schema_version":"1.0"}\n'
            (b_dir / env_name).write_bytes(env_bytes)

            manifest = finalize_assets.finalize_assets(
                input_dir=in_dir,
                output_dir=out_dir,
                app_name="vault-conductor",
                app_version="0.3.1",
            )
            self.assertEqual(manifest.name, "vault-conductor-0.3.1-checksums.txt")
            lines = manifest.read_text(encoding="utf-8").strip().splitlines()
            expected = [
                f"{sha256_bytes(env_bytes)}  {env_name}",
                f"{sha256_bytes(sbom_bytes)}  {sbom_name}",
                f"{sha256_bytes(arch_bytes)}  {arch_name}",
            ]
            self.assertEqual(lines, expected)
            self.assertTrue((out_dir / f"{arch_name}.sha256").is_file())

    def test_finalize_assets_rejects_bad_sidecar_checksum(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            in_dir = tmp_path / "in"
            out_dir = tmp_path / "out"
            in_dir.mkdir()
            arch_name = "vault-conductor-0.3.1-aarch64-apple-darwin.tar.gz"
            (in_dir / arch_name).write_bytes(b"real-content")
            (in_dir / f"{arch_name}.sha256").write_text(
                f"{'0' * 64}  {arch_name}\n",
                encoding="utf-8",
            )
            with self.assertRaises(ValueError):
                finalize_assets.finalize_assets(
                    input_dir=in_dir,
                    output_dir=out_dir,
                    app_name="vault-conductor",
                    app_version="0.3.1",
                )

    def test_finalize_assets_rejects_conflicting_duplicate(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            in_dir = tmp_path / "in"
            (in_dir / "a").mkdir(parents=True)
            (in_dir / "b").mkdir(parents=True)
            arch_name = "vault-conductor-0.3.1-x86_64-apple-darwin.tar.gz"
            (in_dir / "a" / arch_name).write_bytes(b"one")
            (in_dir / "b" / arch_name).write_bytes(b"two")
            with self.assertRaises(ValueError):
                finalize_assets.finalize_assets(
                    input_dir=in_dir,
                    output_dir=tmp_path / "out",
                    app_name="vault-conductor",
                    app_version="0.3.1",
                )

    def test_finalize_assets_rejects_missing_archives(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            in_dir = tmp_path / "in"
            in_dir.mkdir()
            (in_dir / "notes.txt").write_text("no archives here\n", encoding="utf-8")
            with self.assertRaises(ValueError):
                finalize_assets.finalize_assets(
                    input_dir=in_dir,
                    output_dir=tmp_path / "out",
                    app_name="vault-conductor",
                    app_version="0.3.1",
                )

    def test_finalize_assets_rejects_same_input_and_output_dir(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            in_dir = tmp_path / "in"
            in_dir.mkdir()
            arch_name = "vault-conductor-0.3.1-x86_64-unknown-linux-musl.tar.gz"
            arch_path = in_dir / arch_name
            arch_path.write_bytes(b"archive-content")

            with self.assertRaises(ValueError):
                finalize_assets.finalize_assets(
                    input_dir=in_dir,
                    output_dir=in_dir / ".",
                    app_name="vault-conductor",
                    app_version="0.3.1",
                )
            self.assertTrue(arch_path.is_file())

    def test_finalize_assets_rejects_output_dir_containing_input_dir(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            out_dir = tmp_path / "workspace"
            in_dir = out_dir / "nested" / "in"
            in_dir.mkdir(parents=True)
            arch_name = "vault-conductor-0.3.1-x86_64-unknown-linux-musl.tar.gz"
            arch_path = in_dir / arch_name
            arch_path.write_bytes(b"archive-content")

            with self.assertRaises(ValueError):
                finalize_assets.finalize_assets(
                    input_dir=in_dir,
                    output_dir=out_dir,
                    app_name="vault-conductor",
                    app_version="0.3.1",
                )
            self.assertTrue(arch_path.is_file())

    def test_finalize_assets_rejects_manifest_matching_collected_asset(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            in_dir = tmp_path / "in"
            out_dir = tmp_path / "out"
            in_dir.mkdir()
            arch_bytes = b"archive-content"
            (in_dir / "app.zip").write_bytes(arch_bytes)
            (in_dir / "metadata.json").write_text('{"ok": true}\n', encoding="utf-8")

            with self.assertRaisesRegex(ValueError, "app.zip"):
                finalize_assets.finalize_assets(
                    input_dir=in_dir,
                    output_dir=out_dir,
                    app_name="vault-conductor",
                    app_version="0.3.1",
                    checksum_filename="app.zip",
                    verify=False,
                )
            self.assertEqual((in_dir / "app.zip").read_bytes(), arch_bytes)
            self.assertEqual((out_dir / "app.zip").read_bytes(), arch_bytes)

    def test_finalize_assets_rejects_relative_manifest_matching_collected_asset(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            in_dir = tmp_path / "in"
            out_dir = tmp_path / "out"
            in_dir.mkdir()
            arch_bytes = b"archive-content"
            (in_dir / "app.zip").write_bytes(arch_bytes)
            (in_dir / "metadata.json").write_text('{"ok": true}\n', encoding="utf-8")

            with self.assertRaisesRegex(ValueError, "app.zip"):
                finalize_assets.finalize_assets(
                    input_dir=in_dir,
                    output_dir=out_dir,
                    app_name="vault-conductor",
                    app_version="0.3.1",
                    checksum_filename="./app.zip",
                    verify=False,
                )
            self.assertEqual((in_dir / "app.zip").read_bytes(), arch_bytes)
            self.assertEqual((out_dir / "app.zip").read_bytes(), arch_bytes)

    def test_finalize_assets_allows_distinct_manifest_filename(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            in_dir = tmp_path / "in"
            out_dir = tmp_path / "out"
            in_dir.mkdir()
            arch_bytes = b"archive-content"
            meta_bytes = b'{"ok": true}\n'
            (in_dir / "app.zip").write_bytes(arch_bytes)
            (in_dir / "metadata.json").write_bytes(meta_bytes)

            manifest = finalize_assets.finalize_assets(
                input_dir=in_dir,
                output_dir=out_dir,
                app_name="vault-conductor",
                app_version="0.3.1",
                checksum_filename="custom-checksums.txt",
                verify=False,
            )
            self.assertEqual(manifest.name, "custom-checksums.txt")
            self.assertEqual((out_dir / "app.zip").read_bytes(), arch_bytes)
            lines = manifest.read_text(encoding="utf-8").strip().splitlines()
            expected = [
                f"{sha256_bytes(arch_bytes)}  app.zip",
                f"{sha256_bytes(meta_bytes)}  metadata.json",
            ]
            self.assertEqual(lines, expected)


if __name__ == "__main__":
    unittest.main()
