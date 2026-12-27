#!/usr/bin/env python3
"""Controls for recorded-source and harness-settings classification."""

import hashlib
import json
import tempfile
import unittest
from pathlib import Path

import cross_language

MANIFEST_FIXTURES = {
    "Cargo.toml": """[package]
name = "study"
version = "0.1.0"

[package.metadata.dependencies]
format = "1"

[profile.release]
codegen-units = 1

[dev-dependencies]
serde = "1"
serde_json = { version = "1", features = ["std"] }

[patch.crates-io]
serde = "1"
""",
    "csharp/EncodingStudy.csproj": """<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup>
    <TargetFramework>net10.0</TargetFramework>
    <TreatWarningsAsErrors>true</TreatWarningsAsErrors>
  </PropertyGroup>
  <ItemGroup>
    <PackageReference Include="Google.Protobuf" Version="3.36.2" />
    <PackageReference Include="Google.Protobuf.Tools">
      <Version>3.36.2</Version>
    </PackageReference>
  </ItemGroup>
</Project>
""",
    "typescript/package.json": json.dumps(
        {
            "name": "study",
            "private": True,
            "type": "module",
            "devDependencies": {
                "@types/node": "26.6.6",
                "from-git": "git+https://example.invalid/repo#commit1",
            },
            "overrides": {"left-pad": "1.0.0"},
        }
    ),
}


class RecordedSourceTest(unittest.TestCase):
    def setUp(self):
        self._temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self._temporary.cleanup)
        self.study = Path(self._temporary.name)
        names = (
            cross_language.PROVENANCE_SOURCES
            | cross_language.HARNESS_MANIFEST_SOURCES
            | {"schema/game.proto", "typescript/game_pb.ts", "typescript/harness.ts"}
        )
        for name in sorted(names):
            path = self.study / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(MANIFEST_FIXTURES.get(name, f"original {name}\n"))
        self.settings = cross_language.recorded_settings(self.study)
        self.sources = {name: self.digest(name) for name in sorted(names)}

    def digest(self, name):
        return hashlib.sha256((self.study / name).read_bytes()).hexdigest()

    def change(self, name, content):
        (self.study / name).write_text(content)

    def replace(self, name, old, new):
        path = self.study / name
        self.change(name, path.read_text().replace(old, new))

    def test_dependency_versions_are_provenance(self):
        self.replace("Cargo.toml", 'serde = "1"', 'serde = "2"')
        self.replace("Cargo.toml", 'version = "1"', 'version = "2"')
        self.replace("csharp/EncodingStudy.csproj", "3.36.2", "3.37.0")
        package = json.loads((self.study / "typescript/package.json").read_text())
        package["devDependencies"]["@types/node"] = "26.6.11"
        package["overrides"]["left-pad"] = "2.0.0"
        self.change("typescript/package.json", json.dumps(package))
        self.assertEqual(
            sorted(cross_language.HARNESS_MANIFEST_SOURCES),
            sorted(
                cross_language.verify_sources(self.sources, self.settings, self.study)
            ),
        )

    def test_table_version_range_change_fails(self):
        self.replace("Cargo.toml", 'version = "1"', 'version = ">=2"')
        with self.assertRaisesRegex(
            ValueError, "Recorded harness settings differ: Cargo.toml"
        ):
            cross_language.verify_sources(self.sources, self.settings, self.study)

    def test_cargo_metadata_change_fails(self):
        self.replace("Cargo.toml", 'format = "1"', 'format = "2"')
        with self.assertRaisesRegex(
            ValueError, "Recorded harness settings differ: Cargo.toml"
        ):
            cross_language.verify_sources(self.sources, self.settings, self.study)

    def test_cargo_patch_source_change_fails(self):
        self.replace(
            "Cargo.toml",
            '[patch.crates-io]\nserde = "1"',
            '[patch.crates-io]\nserde = { git = "https://example.invalid/repo" }',
        )
        with self.assertRaisesRegex(
            ValueError, "Recorded harness settings differ: Cargo.toml"
        ):
            cross_language.verify_sources(self.sources, self.settings, self.study)

    def test_csharp_version_range_change_fails(self):
        self.replace(
            "csharp/EncodingStudy.csproj",
            'Version="3.36.2"',
            'Version="[3.36.2,4.0.0)"',
        )
        with self.assertRaisesRegex(
            ValueError, "Recorded harness settings differ: csharp/EncodingStudy.csproj"
        ):
            cross_language.verify_sources(self.sources, self.settings, self.study)

    def test_csharp_child_version_condition_change_fails(self):
        self.replace(
            "csharp/EncodingStudy.csproj",
            "<Version>3.36.2</Version>",
            '<Version Condition="false">3.36.2</Version>',
        )
        with self.assertRaisesRegex(
            ValueError, "Recorded harness settings differ: csharp/EncodingStudy.csproj"
        ):
            cross_language.verify_sources(self.sources, self.settings, self.study)

    def test_lockfiles_and_verifier_are_provenance(self):
        changed = cross_language.DEPENDENCY_LOCK_SOURCES | {"cross_language.py"}
        for name in sorted(changed):
            self.change(name, f"updated {name}\n")
        self.assertEqual(
            sorted(changed),
            sorted(
                cross_language.verify_sources(self.sources, self.settings, self.study)
            ),
        )

    def test_build_setting_change_fails(self):
        self.replace("csharp/EncodingStudy.csproj", "net10.0", "net8.0")
        with self.assertRaisesRegex(
            ValueError, "Recorded harness settings differ: csharp/EncodingStudy.csproj"
        ):
            cross_language.verify_sources(self.sources, self.settings, self.study)

    def test_dependency_name_change_fails(self):
        self.replace("Cargo.toml", 'serde = "1"', 'renamed = "1"')
        with self.assertRaisesRegex(
            ValueError, "Recorded harness settings differ: Cargo.toml"
        ):
            cross_language.verify_sources(self.sources, self.settings, self.study)

    def test_dependency_features_change_fails(self):
        self.replace(
            "Cargo.toml",
            'serde = "1"',
            'serde = { version = "1", features = ["derive"] }',
        )
        with self.assertRaisesRegex(
            ValueError, "Recorded harness settings differ: Cargo.toml"
        ):
            cross_language.verify_sources(self.sources, self.settings, self.study)

    def test_csharp_package_metadata_change_fails(self):
        self.replace(
            "csharp/EncodingStudy.csproj",
            '<PackageReference Include="Google.Protobuf"',
            '<PackageReference Include="Google.Protobuf" PrivateAssets="all"',
        )
        with self.assertRaisesRegex(
            ValueError, "Recorded harness settings differ: csharp/EncodingStudy.csproj"
        ):
            cross_language.verify_sources(self.sources, self.settings, self.study)

    def test_csharp_child_version_is_provenance(self):
        self.replace(
            "csharp/EncodingStudy.csproj",
            "<Version>3.36.2</Version>",
            "<Version>3.37.0</Version>",
        )
        self.assertEqual(
            ["csharp/EncodingStudy.csproj"],
            cross_language.verify_sources(self.sources, self.settings, self.study),
        )

    def test_dependency_source_change_fails(self):
        package = json.loads((self.study / "typescript/package.json").read_text())
        package["devDependencies"]["from-git"] = (
            "git+https://example.invalid/repo#commit2"
        )
        self.change("typescript/package.json", json.dumps(package))
        with self.assertRaisesRegex(
            ValueError, "Recorded harness settings differ: typescript/package.json"
        ):
            cross_language.verify_sources(self.sources, self.settings, self.study)

    def test_dependency_override_structure_change_fails(self):
        package = json.loads((self.study / "typescript/package.json").read_text())
        package["overrides"]["new-package"] = "1.0.0"
        self.change("typescript/package.json", json.dumps(package))
        with self.assertRaisesRegex(
            ValueError, "Recorded harness settings differ: typescript/package.json"
        ):
            cross_language.verify_sources(self.sources, self.settings, self.study)

    def test_execution_setting_change_fails(self):
        package = json.loads((self.study / "typescript/package.json").read_text())
        package["type"] = "commonjs"
        self.change("typescript/package.json", json.dumps(package))
        with self.assertRaisesRegex(
            ValueError, "Recorded harness settings differ: typescript/package.json"
        ):
            cross_language.verify_sources(self.sources, self.settings, self.study)

    def test_profile_change_fails(self):
        self.replace("Cargo.toml", "codegen-units = 1", "codegen-units = 0")
        with self.assertRaisesRegex(
            ValueError, "Recorded harness settings differ: Cargo.toml"
        ):
            cross_language.verify_sources(self.sources, self.settings, self.study)

    def test_measured_source_change_fails(self):
        self.change("typescript/harness.ts", "changed harness\n")
        with self.assertRaisesRegex(
            ValueError, "Recorded source differs: typescript/harness.ts"
        ):
            cross_language.verify_sources(self.sources, self.settings, self.study)

    def test_xml_namespace_change_fails(self):
        self.replace(
            "csharp/EncodingStudy.csproj",
            '<Project Sdk="Microsoft.NET.Sdk">',
            '<Project xmlns="http://schemas.microsoft.com/developer/msbuild/2003" Sdk="Microsoft.NET.Sdk">',
        )
        with self.assertRaisesRegex(
            ValueError, "Recorded harness settings differ: csharp/EncodingStudy.csproj"
        ):
            cross_language.verify_sources(self.sources, self.settings, self.study)

    def test_missing_measured_source_fails(self):
        sources = dict(self.sources)
        del sources["typescript/harness.ts"]
        with self.assertRaisesRegex(
            ValueError, "Recorded source manifest omits measured entries"
        ):
            cross_language.verify_sources(
                sources, self.settings, self.study, required=["typescript/harness.ts"]
            )

    def test_missing_provenance_entry_fails(self):
        sources = dict(self.sources)
        del sources["Cargo.lock"]
        with self.assertRaisesRegex(
            ValueError, "Recorded source manifest omits provenance entries"
        ):
            cross_language.verify_sources(sources, self.settings, self.study)

    def test_recorded_without_settings_requires_exact_manifests(self):
        self.replace("Cargo.toml", 'serde = "1"', 'serde = "2"')
        with self.assertRaisesRegex(ValueError, "Recorded source differs: Cargo.toml"):
            cross_language.verify_sources(self.sources, None, self.study)

    def test_missing_settings_entry_fails(self):
        settings = dict(self.settings)
        del settings["Cargo.toml"]
        with self.assertRaisesRegex(ValueError, "Recorded harness settings omit"):
            cross_language.verify_sources(self.sources, settings, self.study)

    def test_unchanged_sources_return_no_drift(self):
        self.assertEqual(
            [], cross_language.verify_sources(self.sources, self.settings, self.study)
        )


if __name__ == "__main__":
    unittest.main()
