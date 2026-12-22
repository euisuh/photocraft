# PSD compatibility dashboard

These reports compare PhotoCraft's CPU composites with the reference images embedded in pinned PSD and PSB samples. They also measure changes after exporting and reopening the same document.

Download the `psd-conformance` artifact from a [Documentation workflow run](https://github.com/storytold/photocraft/actions/workflows/docs.yml), or generate the same HTML reports from the repository root.

```sh
cargo xtask corpus --photoshop --psd --psd-tools
mkdir -p target/psd-conformance
PHOTOCRAFT_FIDELITY_REPORT_DIR="$PWD/target/psd-conformance" \
  cargo test --release --locked -p photocraft-io --features corpus --test corpus oracle
```

Open the reports for Photoshop feature groups, the psd-tools corpus, and the mixed ag-psd and psd-tools corpus. Each file row includes the renderer's pixel difference and the standalone checker's byte comparison and layer-read status. The standalone check uses its default 64 MiB input limit.

To check a local file's format-level round trip, run:

```sh
photocraft-cli check image.psd
```

The checker reads the input without modifying it. Its JSON reports the first different byte, if any, and whether the layer records could be read. The input limit is 64 MiB by default. Set `--max-bytes N` for a larger file. This check exercises the standalone PSD reader and writer. The dashboard also exercises document import, compositing, and export.
