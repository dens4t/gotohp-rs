# gotohp / rs

**A small, unofficial Google Photos uploader with a command line and a local upload desk.**

Drop a batch into the browser or point the CLI at a directory. Watch each file move through the transfer ledger, skip files already in Google Photos, and retry the ones that fail. The neobrutalist UI is embedded in one Rust executable—no Node, browser extensions, or external frontend assets.

![The gotohp upload desk with a yellow drop zone and a live transfer ledger](docs/upload-desk.png)

| What you need | How it works |
| --- | --- |
| **A desktop uploader** | Drag in files, choose an account, and follow the live ledger in your browser. |
| **A scriptable CLI** | Upload directories, set worker counts and albums, and get JSON results. |
| **A headless Armbian box** | Upload directly from disk or run the same browser UI over an SSH tunnel. |

## Quick start

Choose your binary from [Releases](../../releases) or [build from source](#build-from-source).

| Platform | Download |
| --- | --- |
| Windows | `gotohp-rs-windows-x64.exe` or `gotohp-rs-windows-arm64.exe` |
| macOS | `gotohp-rs-macos-arm64` (Apple Silicon) or `gotohp-rs-macos-x64` (Intel) |
| Linux / Armbian | `gotohp-rs-linux-x64`, `gotohp-rs-linux-arm64`, or `gotohp-rs-linux-armv7` |

GitHub Actions builds and tests these binaries and publishes a SHA-256 checksum for each. On macOS and Linux, run `chmod +x <downloaded-file>` before launching it. macOS binaries are not signed or notarized.

1. **Open the desk.** Run `gotohp-rs` with no arguments to open your browser. On a headless machine, use `gotohp-rs serve --no-open --port 8787`. Open the plain local URL printed in the terminal and enter the default desk password `123456` unless you set your own.
2. **Choose an account.** The app reads an existing `gotohp.config` if available. Otherwise, open **Account** to import a compatible gotohp credential or use the Google Embedded Setup flow when accepted by Google.
3. **Review and upload.** Pick or drop media, open **Review selection** to check paths or remove files, then press **Start upload**. The desk shows preparation separately from the upload to Google Photos. The Windows native picker reads files directly; browser selections are copied to the upload machine first. Keep the tab open during that copy.
4. **Check the result.** Use **Failed only** to find problems, retry one file or all failures, or download a JSON report. The tab title shows batch progress. Enable **Notify on finish** and leave the desk open if you want a browser notification with the final counts.

### Resume after a restart

The browser desk saves one batch beside the active config (for example, in `gotohp.config.queue`). Once the local scan or browser copy finishes, you can close the tab or restart the server. Open the desk with the same config and choose **Resume**. The desk uses the original account and album, checks Google Photos before resending any unconfirmed file, and keeps confirmed files out of the upload queue. Album changes run after all files are confirmed. If a restart occurs just after Google creates an album but before the desk saves its key, Google Photos may show an extra album.

Keep files selected by local path unchanged and in the same place until the batch finishes. When resuming, the desk skips sending changed local files and lists them as failures. Browser selections occupy disk space on the upload machine until completion or **Discard queue**. If the initial copy or scan is interrupted before the batch is saved, select the source again. Discarding clears the saved queue and temporary copies without deleting original files or Google Photos media. CLI `upload` does not use the desk's saved queue.

### CLI examples

```sh
gotohp-rs creds list
gotohp-rs creds set you@example.com
gotohp-rs upload ./photos --recursive --threads 4
gotohp-rs upload ./photos --recursive --album AUTO --use-quota --json
```

Use a fixed port such as `gotohp-rs serve --port 8787` if you want the browser to remember notification permission and your opt-in across restarts. Browsers store them per origin, including the port.

Set `GOTOHP_WEB_PASSWORD` in the environment of the machine running gotohp-rs to replace the default, then restart the app. The password is only for the browser desk; CLI uploads do not use it. Browsers unlock for the current server run, and restarting the app invalidates old browser sessions.

Use `gotohp-rs creds add -` to pass a credential via standard input. Use `--config PATH` to select a different settings file. The CLI reads saved accounts from that file and takes upload options from the command line.

## Choose an upload worker count

Workers are simultaneous file uploads. The default is **3**; you can set **1–32** for the next run in **Settings → Upload workers**, or use `--threads` on the CLI.

Click **Test upload speed** to measure from the **machine doing the uploading** and fill in a suggested worker count. The test sends up to 8 MiB of generated data to Cloudflare using the saved proxy, if set. Save settings to apply the suggestion. You can also enter a speed manually and click **Suggest workers**. On the CLI, `gotohp-rs recommend-threads 35` prints `3`.

| Upload speed | Starting workers |
| --- | ---: |
| Under 5 Mbps | 1 |
| 5–under 20 Mbps | 2 |
| 20–under 50 Mbps | 3 |
| 50–under 100 Mbps | 4 |
| 100–under 250 Mbps | 6 |
| 250 Mbps or more | 8 |

These are starting points, not speed guarantees. The test measures the connection to Cloudflare; actual upload throughput depends on files, Wi-Fi, storage, CPU, and Google’s rate limits. If a higher count adds retries or doesn’t improve throughput, lower it. The app does not run the speed test in the background or change an active batch’s worker count.

## Armbian and other headless machines

Run `dpkg --print-architecture` on the board. Choose the **ARM64** build for `arm64`, or the **ARMv7 hard-float** build for `armhf`. The prebuilt Linux binaries require glibc 2.34 or newer and were smoke-tested under QEMU with Debian Bookworm libraries.

Copy the matching executable and `.sha256` file to the board. For ARM64:

```sh
sha256sum -c gotohp-rs-linux-arm64.sha256
chmod +x gotohp-rs-linux-arm64
./gotohp-rs-linux-arm64 serve --no-open --port 8787
```

From your computer, run `ssh -N -L 8787:127.0.0.1:8787 user@armbian`, then open `http://127.0.0.1:8787/` and enter the desk password. For large batches already on the board, use `upload` from its terminal to stream from disk without browser staging.

## Build from source

Install Rust and a C toolchain, then run:

```sh
cargo build --release --locked
cargo test --locked
```

The executable is `target/release/gotohp-rs` (`gotohp-rs.exe` on Windows). To cross-build ARM64 from Debian or Debian WSL:

```sh
sudo apt-get install gcc libc6-dev gcc-aarch64-linux-gnu libc6-dev-arm64-cross
rustup target add aarch64-unknown-linux-gnu
CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc \
  cargo build --release --locked --target aarch64-unknown-linux-gnu
```

For ARMv7, use `gcc-arm-linux-gnueabihf` and `libc6-dev-armhf-cross`, the `armv7-unknown-linux-gnueabihf` target, and `CARGO_TARGET_ARMV7_UNKNOWN_LINUX_GNUEABIHF_LINKER=arm-linux-gnueabihf-gcc`.

## Compatibility

- Shares the upstream YAML config format and search order: beside the executable, in the working directory, then in the user config directory.
- Live Photo pairing and Android token-binding credentials are outside this port’s scope.
- Uses the unofficial Google Photos protocol. Google can change it; mock tests do not verify live uploads or quota behavior.

MIT licensed. Based on [xob0t/gotohp at `1ca29b1`](https://github.com/xob0t/gotohp/tree/1ca29b1). See [LICENSE](LICENSE).
