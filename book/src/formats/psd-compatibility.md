# PSD compatibility dashboard

These reports compare PhotoCraft's CPU composites with the reference images embedded in pinned PSD and PSB samples. They also measure changes after exporting and reopening the same document.

- [Photoshop feature oracles](https://storytold.github.io/photocraft/psd-fidelity-photoshop.html)
- [psd-tools test corpus](https://storytold.github.io/photocraft/psd-fidelity-psd-tools.html)
- [Mixed ag-psd and psd-tools samples](https://storytold.github.io/photocraft/psd-fidelity-psd.html)

To check a local file's format-level round trip, run:

```sh
photocraft-cli check image.psd
```

The checker reads the input without modifying it. Its JSON reports the first different byte, if any, and whether the layer records could be read. The input limit is 64 MiB by default. Set `--max-bytes N` for a larger file. This check exercises the standalone PSD reader and writer. The dashboard also exercises document import, compositing, and export.
