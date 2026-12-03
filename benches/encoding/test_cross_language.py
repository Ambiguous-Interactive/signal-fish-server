#!/usr/bin/env python3
"""Controls for recorded-source provenance classification."""
import hashlib
from pathlib import Path
import tempfile
import unittest

import cross_language


class RecordedSourceTest(unittest.TestCase):
    def setUp(self):
        self._temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self._temporary.cleanup)
        self.study = Path(self._temporary.name)
        self.sources = {}
        names = cross_language.PROVENANCE_SOURCES | {
            'schema/game.proto', 'typescript/game_pb.ts', 'typescript/harness.ts'}
        for name in sorted(names):
            path = self.study / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(f'original {name}\n')
            self.sources[name] = self.digest(name)

    def digest(self, name):
        return hashlib.sha256((self.study / name).read_bytes()).hexdigest()

    def change(self, name, content):
        (self.study / name).write_text(content)

    def test_dependency_manifests_are_provenance(self):
        expected = {
            'Cargo.toml',
            'Cargo.lock',
            'csharp/EncodingStudy.csproj',
            'csharp/packages.lock.json',
            'typescript/package.json',
            'typescript/package-lock.json',
        }
        self.assertEqual(expected, set(cross_language.DEPENDENCY_SOURCES))
        for name in sorted(expected):
            self.change(name, f'updated {name}\n')
        self.assertEqual(sorted(expected),
                         sorted(cross_language.verify_sources(self.sources, self.study)))

    def test_verifier_change_is_provenance(self):
        self.change('cross_language.py', 'updated verifier\n')
        self.assertEqual(['cross_language.py'],
                         cross_language.verify_sources(self.sources, self.study))

    def test_measured_source_change_fails(self):
        self.change('typescript/harness.ts', 'changed harness\n')
        with self.assertRaisesRegex(
                ValueError, 'Recorded source differs: typescript/harness.ts'):
            cross_language.verify_sources(self.sources, self.study)

    def test_missing_provenance_entry_fails(self):
        sources = dict(self.sources)
        del sources['Cargo.lock']
        with self.assertRaisesRegex(
                ValueError, 'Recorded source manifest omits provenance entries'):
            cross_language.verify_sources(sources, self.study)

    def test_unchanged_sources_return_no_drift(self):
        self.assertEqual([], cross_language.verify_sources(self.sources, self.study))


if __name__ == '__main__':
    unittest.main()
