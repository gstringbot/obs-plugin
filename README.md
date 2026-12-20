# GString Captions for OBS

Add the GString Captions audio filter to an OBS source to send gated 16 kHz mono speech to GString. OBS keeps the original broadcast audio. The filter starts when you stream by default. **While streaming or recording** and **Always** are also available.

## Install from GitHub Releases

Download the latest build from **Releases**:

- **Windows (OBS Studio 30+, 64-bit):** Run `gstring-captions-windows-x64-setup.exe`, or extract `gstring-captions-windows-x64.zip` into `C:\ProgramData\obs-studio\plugins\`.
- **macOS (OBS Studio 30+, Apple Silicon & Intel):** Extract `gstring-captions-macos-universal.zip` and move `gstring-captions.plugin` into `~/Library/Application Support/obs-studio/plugins/`.
- **Linux (OBS Studio 30+, x64):** Extract `gstring-captions-linux-x64.tar.gz` into `~/.config/obs-studio/plugins/`.

## Pair on Windows

Use a dashboard, bot and plugin build that support pairing. Enable captions in the dashboard and open **Captions → OBS setup → OBS plugin**.

1. In the OBS Audio Mixer, open **Filters** on your microphone. Add **GString Captions**.
2. In the dashboard, choose **Copy pairing code**. Paste it into **OBS plugin key** and click **Pair** within two minutes. A fresh code replaces the previous unused code.
3. Choose **Add caption display to current scene**. Position the source and reuse it in other scenes. If a source with the same name exists, the plugin leaves it untouched. When pairing again, remove the obsolete display from OBS before adding its replacement.
4. With the filter enabled, OBS idle and your mic unmuted, choose **Test captions for 30 seconds**. Speak a short sentence, pause and check that the words appear in your intended scene. Use **Stop caption test** to end early.

**The test uses caption minutes and sends speech to the live caption outputs, including the Twitch extension if enabled.** It always honors OBS mute. For a private mic test use Caption Studio instead. Avoid running another capture tab or primary filter during setup.

A pass means audio reached the bot, speech was recognized and the paired display acknowledged a new final caption. A hidden browser source can still render. Check the scene visually, including positioning and any video delay.

Pairing stores the capture credential in Windows Credential Manager. The filter keeps the spent code as a reference. The display URL still contains a credential in the OBS scene collection. Keep scene exports private. **Reset links** revokes previous keys and display links. Pair again and replace the display after a reset.

## Manual setup on all platforms

Use **Copy key** and paste the key into **OBS plugin key**. Open **Browser source URL** in the dashboard, copy it into a new OBS Browser Source and match the displayed dimensions. This path works for existing installations. OBS masks the key in the dialog and stores it in plaintext in the scene collection. With a manual key the test accepts any connected display for the channel, excluding Studio previews.

## Audio and guests

- Start with **Normal** and 100 ms audio frames. A shorter frame can send the start of a word earlier. Test 20, 40 or 50 ms on your connection. The adaptive gate and high-frequency filter are optional.
- To caption a separate speaker, add a second filter to an isolated audio source such as a Discord application capture. Select **Isolated guest source** before starting capture. Use a separate pairing code or the same manual key for the channel. Keep the first filter in primary mode. A second primary takes over the first.
- One guest is supported per channel. It needs a connected primary, uses additional recognition minutes and publishes only finalized captions labeled **Guest**. Each source has its own mute. Mute both for privacy. Avoid capturing a desktop mix that also contains either voice.
- In **Caption Studio**, use **Caption sync delay** when the video trails the captions. Record a short sample, measure how early the words appear and enter that delay in milliseconds, up to 5000. If captions trail the video, increasing this setting will make it worse.

## Build from source

Requires Rust (`rustup`, stable toolchain).

```bash
cargo build --release
```

Run tests:

```bash
cargo test
```

On Windows, you can build and install locally in one step:

```powershell
.\install-windows.ps1
```

## Publishing a release (for maintainers)

1. Bump `version` in `Cargo.toml` (and `Cargo.lock`) and commit to `main`.
2. Tag and push:
   ```bash
   git tag v0.1.1
   git push origin v0.1.1
   ```
3. `.github/workflows/release.yml` runs tests, compiles Windows (`.exe` installer + `.zip`), macOS (Universal `.plugin.zip`), and Linux (`.tar.gz`), generates `SHA256SUMS.txt` and signed GitHub build provenance attestations, and publishes them to GitHub Releases.
4. Set `NEXT_PUBLIC_OBS_PLUGIN_URL=https://github.com/gstringbot/obs-plugin/releases/latest` in the GString dashboard's Vercel environment variables (one-time).

## License

MIT — see [LICENSE](LICENSE).
