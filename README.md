# CD Ripper

A desktop app that copies the tracks of an audio CD to MP3 or FLAC files. It finds the names and the album art online, and you can change both.

![CD Ripper with the tracks of an album, their names and the album art](docs/screenshot.png)

## Install

You need [Rust](https://www.rust-lang.org/tools/install) 1.92 or later, and a CD drive.

**Mac.** Install the Xcode command line tools (`xcode-select --install`), then run:

```sh
bash build-mac.sh
```

It creates `target/release/CD Ripper.app`, which you can drag into Applications.

**Windows.** Install the Visual Studio C++ Build Tools, then run this in the folder that holds `Cargo.toml`:

```powershell
cargo build --release
```

It creates `target\release\cd-ripper.exe`.

**Linux.** Debian and Ubuntu need `build-essential pkg-config libssl-dev libxkbcommon-x11-0`. Then run `cargo run --release`.

## Use

1. Put in an audio CD and select **Read CD**. The app lists the tracks and looks up their names. If the CD was released more than once, choose the release.
2. Correct any names. A track with an empty artist gets the album artist.
3. To change the album art, select it or drop an image on the window. The image becomes an 800x800 JPEG, cropped around the centre.
4. Choose **MP3**, **FLAC** or **Both**, and the music folder.
5. Select **Rip**. **Stop** ends it and keeps the tracks that are finished.

Files are saved as `Artist/Album/01 Title.mp3`. If the disc number is `1/2`, the name starts with `1-01`.

To change the names or the art after a rip, edit them and select **Save tags**. This changes the tags inside the files of the CD in the window. It doesn't rename the files.

### If the names aren't found

Type the artist, the album or both, and select **Look up**. It then searches by name, and offers releases with the same number of tracks. You can also type every name yourself.

### MP3 or FLAC

| | MP3 | FLAC |
|---|---|---|
| Sound | 320 kbps, which discards some detail | An exact copy of what the drive read |
| BPM Analyser, Lyrics Player, Lyrics Sync | Works | Doesn't work |

## What is sent

The app sends MusicBrainz the positions of the tracks on the CD, or the artist and album that you typed. It gets the album art from the Cover Art Archive. No sound is sent.

MusicBrainz asks apps to include a way to contact their maker, and this app doesn't include one yet. To add yours, edit `USER_AGENT` in `src/lookup.rs`. MusicBrainz is free for non-commercial use.

## Known limits

- A drive can misread a scratch without reporting an error. The app can't detect that, because it reads each track once and doesn't compare it with other people's copies.
- A part that the drive reports as unreadable is tried eight times. The track then fails, and the others continue.
- The year is that of the first release of the album, not of your copy.
- Only the first drive that holds an audio CD is used.
- Music hidden before track 1 is not copied.
- Chinese, Japanese and Korean names are likely to appear as empty boxes, because the built-in fonts don't include those characters. The tags are still right.
- Dropping an image doesn't work on Linux under Wayland. Select the album art instead.
- The app is not approved by Apple, so macOS warns about it or blocks it if you send it to someone else.

## Code

| File | Purpose |
|---|---|
| `src/main.rs` | The window and its controls |
| `src/disc.rs` | Finds the CD, lists its tracks and reads their sound |
| `src/lookup.rs` | Finds names on MusicBrainz and art in the Cover Art Archive |
| `src/rip.rs` | Copies the chosen tracks to files |
| `src/encode.rs` | Makes MP3 and FLAC |
| `src/tags.rs` | Stores the names and art, and names the files |
| `src/artwork.rs` | Resizes the album art |
| `src/awake.rs` | Keeps the computer awake during a rip |
| `build.rs` | Puts the icon in the Windows `.exe` |
| `build-mac.sh` | Builds the Mac app |

Run the tests with `cargo test`. They use a pretend CD, so they don't need a drive. If `ffmpeg` is installed, they also check the sound of the files. `cargo test -- --ignored` checks the lookups against the real MusicBrainz and Cover Art Archive.

## License

[MIT](LICENSE). The MP3 encoder, [LAME](https://lame.sourceforge.io), is built into the app and has the LGPL licence, which adds conditions if you give the app to others.
