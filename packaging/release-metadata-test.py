import runpy
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest

metadata = runpy.run_path(str(Path(__file__).with_name("release-metadata.py")))


class ReleaseMetadataTests(unittest.TestCase):
    def test_package_manifests_use_release_assets_and_checksums(self):
        with TemporaryDirectory() as folder:
            output = Path(folder)
            version = "1.2.3"
            checksums = output / "SHA256SUMS.txt"
            checksums.write_text(
                f"{'a' * 64}  photocraft-{version}-macos-universal.dmg\n"
                f"{'b' * 64} *photocraft-{version}-windows-x64.msi\n"
            )
            metadata["write_packages"](version, metadata["checksums"](checksums), output)
            cask = (output / "photocraft.rb").read_text()
            self.assertIn('version "1.2.3"', cask)
            self.assertIn('a' * 64, cask)
            winget = (output / "Storytold.PhotoCraft.yaml").read_text()
            self.assertIn("PackageVersion: 1.2.3", winget)
            self.assertIn("Architecture: x64", winget)
            self.assertIn('B' * 64, winget)
            with self.assertRaises(ValueError):
                metadata["write_packages"](version, {}, output)

    def test_notes_group_changes_and_exclude_integration_bot(self):
        notes = metadata["release_notes"](
            "dev\tfeat(cli): Export images\ndev\tfix: Keep originals\n"
            "dev\tperf!: Move layers faster\nautocraft-bot[bot]\tfix: Batch merge\n",
            "Safer batch exports.",
        )
        self.assertIn("## Highlights\n\nSafer batch exports.", notes)
        self.assertIn("## Features\n\n- Export images", notes)
        self.assertIn("## Fixes\n\n- Keep originals", notes)
        self.assertIn("## Performance\n\n- Move layers faster", notes)
        self.assertNotIn("Batch merge", notes)


if __name__ == "__main__":
    unittest.main()
