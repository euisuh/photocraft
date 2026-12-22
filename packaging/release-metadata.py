"""Generate package manifests and draft notes from release inputs."""

import argparse
from pathlib import Path
import re
import subprocess


def checksums(path):
    return {name.lstrip("*"): digest for digest, name in
            (line.split(maxsplit=1) for line in path.read_text().splitlines() if line.strip())}


def write_packages(version, sums, output):
    def digest(name):
        value = sums.get(name, "")
        if not re.fullmatch(r"[0-9a-fA-F]{64}", value):
            raise ValueError(f"missing or invalid SHA-256 for {name}")
        return value

    dmg = f"photocraft-{version}-macos-universal.dmg"
    template = Path(__file__).with_name("homebrew") / "photocraft.rb"
    (output / "photocraft.rb").write_text(
        template.read_text().replace("@VERSION@", version).replace("@SHA256@", digest(dmg))
    )
    installers = []
    for arch in ("x64", "x86", "arm64"):
        name = f"photocraft-{version}-windows-{arch}.msi"
        if name in sums:
            installers.append(
                f"- Architecture: {arch}\n"
                f"  InstallerUrl: https://github.com/storytold/photocraft/releases/download/v{version}/{name}\n"
                f"  InstallerSha256: {digest(name).upper()}\n"
            )
    if not installers:
        raise ValueError("release has no Windows MSI installers")
    (output / "Storytold.PhotoCraft.yaml").write_text(
        f"""# yaml-language-server: $schema=https://aka.ms/winget-manifest.singleton.1.6.0.schema.json
PackageIdentifier: Storytold.PhotoCraft
PackageVersion: {version}
PackageLocale: en-US
Publisher: Storytold
PackageName: PhotoCraft
PackageUrl: https://getartcraft.com/apps/photocraft
License: MIT OR Apache-2.0
ShortDescription: Native layered image editor with PSD support.
InstallerType: wix
Installers:
{''.join(installers)}ManifestType: singleton
ManifestVersion: 1.6.0
"""
    )


def release_notes(log, highlights):
    groups = {"feat": ("Features", []), "fix": ("Fixes", []), "perf": ("Performance", [])}
    for line in log.splitlines():
        author, _, subject = line.partition("\t")
        if author.casefold().startswith("autocraft-bot"):
            continue
        match = re.fullmatch(r"(feat|fix|perf)(?:\([^)]+\))?!?: (.+)", subject)
        if match:
            entries = groups[match[1]][1]
            bullet = f"- {match[2]}"
            if bullet not in entries:
                entries.append(bullet)
    sections = ["## Highlights\n\n" + highlights.strip()]
    sections.extend(f"## {title}\n\n" + "\n".join(entries) for title, entries in groups.values() if entries)
    return "\n\n".join(sections) + "\n"


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("version")
    parser.add_argument("checksums", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--previous", default="")
    args = parser.parse_args()
    if not re.fullmatch(r"\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?", args.version):
        parser.error("expected a release version")
    args.output.mkdir(parents=True, exist_ok=True)
    write_packages(args.version, checksums(args.checksums), args.output)
    span = [f"{args.previous}..HEAD"] if args.previous else ["-n", "150", "HEAD"]
    log = subprocess.check_output(["git", "log", "--format=%an%x09%s", *span], text=True)
    highlights = Path(f"packaging/highlights/{args.version}.md")
    summary = highlights.read_text() if highlights.is_file() else "See the changes below and the [project scorecard](https://github.com/storytold/photocraft/blob/main/docs/scorecard.md)."
    (args.output / "notes.md").write_text(release_notes(log, summary))


if __name__ == "__main__":
    main()
