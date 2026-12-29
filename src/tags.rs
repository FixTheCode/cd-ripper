/// the names of an album and its tracks, and how they are stored in MP3 and FLAC files.
use crate::encode::Format;

use id3::frame::{Picture, PictureType};
use id3::{ErrorKind, Tag, TagLike, Version};

use std::error::Error;
use std::fs::OpenOptions;
use std::path::{Path, PathBuf};

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

// 255 bytes is the most that Windows, macOS and Linux allow for one name. Windows also limits the
// whole path to about 260 characters, so stay well below
const MAX_NAME_CHARS: usize = 80;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Album {
    pub title: String,
    pub artist: String,
    pub year: String,
    pub genre: String,
    /// Such as "1" or "1/2".
    pub disc: String,
    pub tracks: Vec<TrackNames>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct TrackNames {
    pub number: u8,
    pub title: String,
    /// Empty if it is the artist of the album.
    pub artist: String,
}

impl Album {
    pub fn track_artist<'a>(&'a self, track: &'a TrackNames) -> &'a str {
        match track.artist.trim() {
            "" => self.artist.trim(),
            artist => artist,
        }
    }

    /// Where a track is saved: `Artist/Album/01 Title.mp3` in the music folder.
    pub fn path(&self, music: &Path, track: &TrackNames, format: Format) -> PathBuf {
        let mut name = format!("{:02}", track.number);
        // the discs of a set share a folder, so their tracks need different names
        if let Some((disc, total)) = self.disc.split_once('/')
            && total.trim().parse().is_ok_and(|total: u32| total > 1)
        {
            name = format!("{}-{name}", disc.trim());
        }
        let title = track.title.trim();
        if !title.is_empty() {
            name = format!("{name} {title}");
        }

        music
            .join(file_name(&self.artist, "Unknown artist"))
            .join(file_name(&self.title, "Unknown album"))
            // not with_extension, which would cut a title after its last full stop
            .join(format!("{}.{}", file_name(&name, "Track"), format.extension()))
    }

    /// Writes the names and the art into a file. Other tags in it are kept.
    pub fn write(
        &self,
        path: &Path,
        format: Format,
        track: &TrackNames,
        art: Option<&[u8]>,
    ) -> Result<()> {
        match format {
            Format::Mp3 => self.write_mp3(path, track, art),
            Format::Flac => self.write_flac(path, track, art),
        }
    }

    /// The same, for a finished file. It is changed in a copy that then takes its place, so a failure
    /// leaves the file as it was.
    pub fn update(
        &self,
        path: &Path,
        format: Format,
        track: &TrackNames,
        art: Option<&[u8]>,
    ) -> Result<()> {
        // a rename would replace a write-protected file
        OpenOptions::new().write(true).open(path)?;

        let copy = TempFile::beside(path)?;
        std::fs::copy(path, &copy.0)?;
        self.write(&copy.0, format, track, art)?;
        copy.move_to(path)
    }

    fn write_mp3(&self, path: &Path, track: &TrackNames, art: Option<&[u8]>) -> Result<()> {
        let mut tag = match Tag::read_from_path(path) {
            Ok(tag) => tag,
            // older players don't know version 2.4
            Err(error) if matches!(error.kind, ErrorKind::NoTag) => {
                Tag::with_version(Version::Id3v23)
            }
            Err(error) => return Err(error.into()),
        };

        // the frame for the year depends on the version
        let year = if tag.version() == Version::Id3v24 { "TDRC" } else { "TYER" };
        for (id, value) in [
            ("TIT2", track.title.trim()),
            ("TPE1", self.track_artist(track)),
            ("TALB", self.title.trim()),
            ("TPE2", self.artist.trim()),
            (year, self.year.trim()),
            ("TCON", self.genre.trim()),
            ("TPOS", self.disc.trim()),
            ("TRCK", &format!("{}/{}", track.number, self.tracks.len())),
        ] {
            tag.remove(id);
            if !value.is_empty() {
                tag.set_text(id, value);
            }
        }

        tag.remove_picture_by_type(PictureType::CoverFront);
        if let Some(art) = art {
            tag.add_frame(Picture {
                mime_type: "image/jpeg".to_string(),
                picture_type: PictureType::CoverFront,
                description: String::new(),
                data: art.to_vec(),
            });
        }

        let version = tag.version();
        Ok(tag.write_to_path(path, version)?)
    }

    fn write_flac(&self, path: &Path, track: &TrackNames, art: Option<&[u8]>) -> Result<()> {
        let mut tag = metaflac::Tag::read_from_path(path)?;

        let (disc, discs) = self.disc.split_once('/').unwrap_or((&self.disc, ""));
        for (key, value) in [
            ("TITLE", track.title.trim()),
            ("ARTIST", self.track_artist(track)),
            ("ALBUM", self.title.trim()),
            ("ALBUMARTIST", self.artist.trim()),
            ("DATE", self.year.trim()),
            ("GENRE", self.genre.trim()),
            ("DISCNUMBER", disc.trim()),
            ("DISCTOTAL", discs.trim()),
            ("TRACKNUMBER", &track.number.to_string()),
            ("TRACKTOTAL", &self.tracks.len().to_string()),
        ] {
            tag.remove_vorbis(key);
            if !value.is_empty() {
                tag.set_vorbis(key, vec![value]);
            }
        }

        let cover = metaflac::block::PictureType::CoverFront;
        tag.remove_picture_type(cover);
        if let Some(art) = art {
            tag.add_picture("image/jpeg", cover, art.to_vec());
        }

        Ok(tag.write_to_path(path)?)
    }
}

/// An unfinished file in the folder of the finished one. It is removed if it isn't moved.
pub struct TempFile(pub PathBuf);

impl TempFile {
    pub fn beside(path: &Path) -> Result<Self> {
        let folder = path.parent().ok_or("the file has no folder")?;
        let extension = path.extension().unwrap_or_default().to_string_lossy();
        Ok(Self(folder.join(format!(".cd-ripper-{}-{extension}.tmp", std::process::id()))))
    }

    pub fn move_to(self, path: &Path) -> Result<()> {
        // the names must be on the disk before the old file is gone
        OpenOptions::new().write(true).open(&self.0)?.sync_all()?;
        Ok(std::fs::rename(&self.0, path)?)
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        // fails after a move, because the file is gone
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Makes a name that Windows, macOS and Linux all accept.
fn file_name(name: &str, if_empty: &str) -> String {
    let name: String = name
        .trim()
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '|' => '-',
            '"' => '\'',
            '<' | '>' | '?' | '*' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .take(MAX_NAME_CHARS)
        .collect();

    // Windows drops a full stop or space at the end. one at the start hides the file elsewhere
    let name = name.trim_end_matches(['.', ' ']).trim_start_matches(['.', ' ']);
    if name.is_empty() {
        return if_empty.to_string();
    }

    // Windows keeps these for devices, whatever follows the first full stop
    let device = name.split('.').next().unwrap_or_default().trim_end().to_uppercase();
    let numbered = |prefix: &str| {
        device
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.len() == 1 && rest.chars().all(|c| c.is_ascii_digit()))
    };
    if ["CON", "PRN", "AUX", "NUL"].contains(&device.as_str()) || numbered("COM") || numbered("LPT")
    {
        return format!("{name}_");
    }

    name.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn album(disc: &str) -> Album {
        Album {
            title: "Back in Black".to_string(),
            artist: "AC/DC".to_string(),
            disc: disc.to_string(),
            ..Default::default()
        }
    }

    fn track(title: &str) -> TrackNames {
        TrackNames { number: 3, title: title.to_string(), artist: String::new() }
    }

    #[test]
    fn files_go_in_a_folder_for_the_artist_and_album() {
        let path = |disc, title| album(disc).path(Path::new("Music"), &track(title), Format::Mp3);
        let folder = Path::new("Music").join("AC-DC").join("Back in Black");

        assert_eq!(path("1", "Shoot to Thrill"), folder.join("03 Shoot to Thrill.mp3"));
        assert_eq!(path("2/2", "Vol. 4"), folder.join("2-03 Vol. 4.mp3"));
        assert_eq!(path("1/1", ""), folder.join("03.mp3"));
        assert_eq!(
            Album::default().path(Path::new("Music"), &track("What?"), Format::Flac),
            Path::new("Music").join("Unknown artist").join("Unknown album").join("03 What_.flac")
        );
    }

    #[test]
    fn names_are_safe_on_every_system() {
        for (name, expected) in [
            ("..", "none"),
            ("../../etc", "-..-etc"),
            ("C:\\Windows", "C--Windows"),
            ("R.E.M.", "R.E.M"),
            ("...And Justice", "And Justice"),
            ("con", "con_"),
            ("COM1.x", "COM1.x_"),
            ("Common People", "Common People"),
            ("Björk", "Björk"),
            ("tab\there", "tab_here"),
        ] {
            assert_eq!(file_name(name, "none"), expected);
        }
        assert_eq!(file_name(&"é".repeat(300), "none").chars().count(), MAX_NAME_CHARS);
    }
}
