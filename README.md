# Image Optimizer

One file. Nothing to install. It optimizes JPEG, PNG, and WebP with the real `jpegoptim`, `pngcrush`, and `cwebp` tools, which are packed inside the app. iPhone photos (HEIC) can be added too. They are saved as JPEG, or as PNG when the photo has transparency. The app does not write HEIC.

## Use it

Linux / WSL: run `./image-optimizer`. The window opens in **Simple**.

1. Pick a style. **Smaller file** keeps the full size. **For the web** shrinks the long side to 1600 px. **For email** shrinks the long side to 1200 px and saves JPEG or PNG only. **Perfect quality** does not reduce quality. **Smallest PNG** saves every file as PNG with maximum compression. That one is slow.
2. Optional: set **Max size per file**. It starts on **Off**. The other choices are 500 KB, 1 MB, 2 MB, and 5 MB. Advanced can type a different KB value. Each file is handled on its own.
3. Click **Add images** at the bottom, or drop files onto the window. iPhone photos work the same as JPEG. If a folder also contains files this app cannot use, one line says what was left out, for example: Skipped 3 files: 2 GIF, 1 video.
4. Click **Optimize**.

Originals stay untouched. Results land in an `optimized` folder next to the first image. Click a file to compare before and after. The same button stays at the bottom while you scroll.

If two files in one batch would save as the same name, the later one is saved as `name (2)`, then `name (3)`, and that row says `Saved as name (2).jpg`. Running that batch again replaces those files.

**Advanced**, in the header, opens the rest: quality sliders, resize, a custom max size in KB, output folder, metadata, PNG maximum compression, per-file format (Best, JPEG, PNG, WebP, or Skip), add by path, and the command that ran. Check files to change their format together.

**Your settings** appears when a control no longer matches a style. In Advanced, clicking it scrolls the controls into view when a preview would hide them. Picking a style again resets those controls and keeps the output folder. Changing a style, the max size, or a slider brings the button back to **Optimize**.

Windows: run `image-optimizer.exe`. It uses the normal Windows file dialog.

The first launch unpacks the tools into `~/.cache/image-optimizer/bin/`. If `libxkbcommon-x11` or `libxcb-xkb` is missing, it also unpacks that library into `~/.cache/image-optimizer/lib/`. You do not place those files yourself.

## Defaults

- **Smaller file** (Compress) is the starting preset: full size, JPEG max quality 90, WebP quality 80, Best format. **For the web** (Web) is the same with resize on at 1600 px. **For email** (Email) shrinks the long side to 1200 px and does not enlarge smaller images. JPEG is capped at 85 and written progressive. Camera and location data are removed, and the color profile stays. Photos save as JPEG. Graphics and images with transparency save as PNG with normal compression. WebP is not used. **Perfect quality** (Lossless) turns on lossless JPEG and lossless WebP. **Smallest PNG** saves every file as PNG and turns on maximum compression. Any other slider change is **Your settings** (Custom).
- JPEG max quality is 90 (`jpegoptim --max=90`). **For email** uses 85 (`jpegoptim --max=85`) and `jpegoptim --all-progressive`. Move the slider to change the cap. Lossless JPEG turns the cap off.
- Files already saved at 90 or below are only optimized losslessly.
- WebP quality is 80. Lossless WebP and images with transparency use `cwebp -lossless -z 6 -exact`.
- PNG uses `pngcrush -reduce`. Maximum compression adds `-brute` and is slow. **For email** does not turn that on.
- Strip metadata is off, except in **For email**. Stripping removes comments, Exif, IPTC, and XMP, and keeps the ICC profile (`jpegoptim --keep-icc`, and pngcrush does not remove `iCCP`).
- Resize is off in **Compress**. **Web** turns it on at 1600 px. **For email** turns it on at 1200 px and does not enlarge a smaller image. Size chips are 800, 1200, 1600, and 1920. That is what cuts multi‑megabyte photos down for the web and for email.
- **Max size per file** is off until you pick one. JPEG uses `jpegoptim --size`, and WebP uses `cwebp -size`. Quality is not pushed below 60 (or below the quality you set, if that is lower). PNG has no quality knob, so the long side shrinks by about 15% and the file is tried again. Nothing is shrunk below 1000 px. If the file still does not fit, the row says so and the smallest version is kept. Saved settings from older versions have no max size, so they stay off.
- Recommend compares candidates and picks the smaller format. WebP has to be at least 8% smaller than JPEG (photos) or PNG (graphics), and the winner has to save at least 3%, or the original is kept. **For email** never offers WebP. It keeps that JPEG-or-PNG choice.

## Releases

Pushing a tag such as `v0.1.0` builds both binaries and attaches them to a GitHub release.

- `image-optimizer-linux-x86_64`
- `image-optimizer-windows-x86_64.exe`

`chmod +x` the Linux file, then run it. On Windows, download the exe and double-click it.

The app checks that release once a day. Click **Update** in the window to replace the file you are running.

## Build

Linux, about 2 minutes if the tools are already built:

1. `./scripts/build-tools.sh`
2. `cargo build --release`
3. Ship `target/release/image-optimizer`.

Windows, about 15 minutes, needs Docker:

1. `./scripts/build-windows.sh`
2. Ship `target/x86_64-pc-windows-gnu/release/image-optimizer.exe`.

## Licenses

The download is one file. The GUI is MIT. jpegoptim, pngcrush, cwebp, and heif-dec are stored inside that file and run as separate programs.

jpegoptim is GPL-3.0-or-later. Its corresponding source is jpegoptim 1.5.6 and libjpeg-turbo 3.0.4, built by the scripts in this repository. This software is based in part on the work of the Independent JPEG Group.

pngcrush 1.8.13 is modified: the Adler32 option is compiled only when libpng still provides it. cwebp is the unmodified libwebp 1.6.0 binary. heif-dec is the libheif 1.23.7 example, statically linked with libde265 1.1.3. Both of those libraries are LGPL-3.0-or-later. Linux may also unpack libxkbcommon-x11 and libxcb-xkb. Open Licenses in the app for the full texts.
