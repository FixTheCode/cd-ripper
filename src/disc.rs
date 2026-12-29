/// finds the audio CD, lists its tracks and reads their sound.
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use cd_da_reader::{CdReader, CdReaderError, ReadOptions, RetryConfig, Toc};
use sha1::{Digest, Sha1};

use std::error::Error;
use std::fmt;
use std::time::Duration;

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

pub const SECTORS_PER_SECOND: u32 = 75;
pub const SECTOR_BYTES: usize = 2352;

/// How much is read at once. Stop and the progress are updated this often. It is a third of a second
/// of music.
pub const SECTORS_PER_READ: u32 = 26;

// addresses on a disc start 2 seconds before the first track
const LEAD_IN: u32 = 150;

// the unused space between the music and the data of a CD that has both
const SESSION_GAP: u32 = 11_400;

// tries for each read. a scratch can often be read after a few
const ATTEMPTS: u8 = 8;

#[derive(Clone, Debug, PartialEq)]
pub struct DiscTrack {
    pub number: u8,
    /// The first sector.
    pub start: u32,
    pub sectors: u32,
}

impl DiscTrack {
    pub fn duration(&self) -> Duration {
        Duration::from_secs_f64(f64::from(self.sectors) / f64::from(SECTORS_PER_SECOND))
    }
}

/// The audio tracks of a disc.
#[derive(Clone, Debug, PartialEq)]
pub struct Contents {
    pub tracks: Vec<DiscTrack>,
    /// Identifies the disc on MusicBrainz.
    pub id: String,
    /// The positions of the tracks, for discs that MusicBrainz doesn't know by their id.
    pub positions: String,
}

impl Contents {
    pub fn new(toc: &Toc) -> Result<Self> {
        let last = toc
            .tracks
            .iter()
            .rposition(|track| track.is_audio)
            .ok_or("this disc has no music on it")?;

        // where the track at this place in the list ends
        let end = |index: usize| match toc.tracks.get(index + 1) {
            None => toc.leadout_lba,
            Some(next) if index == last => next.start_lba.saturating_sub(SESSION_GAP),
            Some(next) => next.start_lba,
        };

        let mut tracks = Vec::new();
        for (index, track) in toc.tracks.iter().enumerate() {
            if track.is_audio {
                let sectors = end(index)
                    .checked_sub(track.start_lba)
                    .filter(|sectors| *sectors > 0)
                    .ok_or("the track list of this disc is damaged")?;
                tracks.push(DiscTrack { number: track.number, start: track.start_lba, sectors });
            }
        }

        // data after the music doesn't count. data before it does
        let counted = &toc.tracks[..=last];
        let last_number = counted[last].number;
        let lead_out = end(last) + LEAD_IN;

        // https://musicbrainz.org/doc/Disc_ID_Calculation
        let mut offsets = [0; 100];
        offsets[0] = lead_out;
        for track in counted {
            if let Some(offset) = offsets.get_mut(usize::from(track.number)) {
                *offset = track.start_lba + LEAD_IN;
            }
        }
        let mut hash = Sha1::new();
        hash.update(format!("{:02X}{last_number:02X}", toc.first_track));
        for offset in offsets {
            hash.update(format!("{offset:08X}"));
        }
        let id = BASE64_STANDARD
            .encode(hash.finalize())
            .replace('+', ".")
            .replace('/', "_")
            .replace('=', "-");

        let mut positions = format!("{} {last_number} {lead_out}", toc.first_track);
        for track in counted {
            positions += &format!(" {}", track.start_lba + LEAD_IN);
        }

        Ok(Self { tracks, id, positions })
    }
}

#[derive(Debug)]
pub enum FindError {
    NoDrive,
    NoDisc,
    Failed(Box<dyn Error + Send + Sync>),
}

impl fmt::Display for FindError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            // macOS only lists a drive once it has a disc
            Self::NoDrive if cfg!(target_os = "macos") => {
                write!(f, "No CD was found. If you just put it in, wait a few seconds and try again")
            }
            Self::NoDrive => write!(f, "This computer has no CD drive, or it is not connected"),
            Self::NoDisc => write!(
                f,
                "There is no audio CD in the drive. If you just put it in, wait a few seconds and try again"
            ),
            Self::Failed(error) => write!(f, "Could not read the CD: {error}"),
        }
    }
}

/// Where the sound comes from.
#[derive(Clone, Debug, PartialEq)]
pub enum Source {
    Drive(String),
    /// Stands in for a CD on a computer without a drive.
    #[cfg(debug_assertions)]
    Image(std::path::PathBuf),
}

/// An open disc.
pub enum Disc {
    Drive(CdReader),
    #[cfg(debug_assertions)]
    Image(image::Image),
}

/// Finds the first drive with an audio CD. This can take seconds while the disc starts to spin.
pub fn find() -> std::result::Result<(Source, Contents), FindError> {
    #[cfg(debug_assertions)]
    if let Some(path) = std::env::var_os("CD_RIPPER_TEST_DISC") {
        let source = Source::Image(path.into());
        let contents = Disc::open(&source)
            .and_then(|disc| disc.contents())
            .map_err(FindError::Failed)?;
        return Ok((source, contents));
    }

    let drives = CdReader::list_drives().map_err(|error| FindError::Failed(explain(error)))?;
    if drives.is_empty() {
        return Err(FindError::NoDrive);
    }

    if let Some(drive) = drives.iter().find(|drive| drive.has_audio_cd) {
        let source = Source::Drive(drive.path.clone());
        let contents = Disc::open(&source)
            .and_then(|disc| disc.contents())
            .map_err(FindError::Failed)?;
        return Ok((source, contents));
    }

    // an empty drive and a drive that we may not use look the same in the list
    for drive in &drives {
        if let Err(CdReaderError::Io(error)) = CdReader::open(drive)
            && error.kind() == std::io::ErrorKind::PermissionDenied
        {
            return Err(FindError::Failed(
                format!("the system doesn't let this app use the drive {}", drive.path).into(),
            ));
        }
    }

    Err(FindError::NoDisc)
}

// the library's own message for a scratch is a list of codes
fn explain(error: CdReaderError) -> Box<dyn Error + Send + Sync> {
    match error {
        CdReaderError::Scsi(error) => {
            let reason = match error.sense_key {
                Some(2) => "the drive is not ready",
                Some(3) => "the disc is scratched or dirty here",
                Some(4) => "the drive has a fault",
                _ => "the drive refused to read this part",
            };
            let codes = [error.sense_key, error.asc, error.ascq]
                .map(|code| code.map_or("--".to_string(), |code| format!("{code:02X}")));
            format!("{reason} (code {})", codes.join("/")).into()
        }
        CdReaderError::Io(error) => error.into(),
        error => error.into(),
    }
}

impl Disc {
    pub fn open(source: &Source) -> Result<Self> {
        match source {
            Source::Drive(path) => CdReader::open_path(path).map(Self::Drive).map_err(explain),
            #[cfg(debug_assertions)]
            Source::Image(path) => Ok(Self::Image(image::Image::open(path)?)),
        }
    }

    pub fn contents(&self) -> Result<Contents> {
        match self {
            Self::Drive(reader) => Contents::new(&reader.read_toc().map_err(explain)?),
            #[cfg(debug_assertions)]
            Self::Image(image) => Contents::new(&image.toc()?),
        }
    }

    /// Reads sound as 16-bit little-endian stereo at 44.1 kHz.
    pub fn read(&self, start: u32, sectors: u32) -> Result<Vec<u8>> {
        let sound = match self {
            Self::Drive(reader) => {
                let options = ReadOptions::default()
                    .with_retry(RetryConfig::default().with_max_attempts(ATTEMPTS));
                reader.read_sector_range(start, sectors, &options).map_err(explain)?
            }
            #[cfg(debug_assertions)]
            Self::Image(image) => image.read(start, sectors)?,
        };

        if sound.len() != sectors as usize * SECTOR_BYTES {
            return Err("the drive returned too little sound".into());
        }
        Ok(sound)
    }
}

/// a pretend CD, for tests and for trying the app without a drive. it is not in release builds.
///
/// `disc.pcm` holds the sound. `disc.txt` beside it has the first sector of each track, one on each
/// line, and then the sector where the disc ends. sectors listed after "bad" can't be read.
#[cfg(debug_assertions)]
pub mod image {
    use super::{Result, SECTOR_BYTES};
    use cd_da_reader::{Toc, Track, lba_to_msf};

    use std::fs::File;
    use std::io::{Read, Seek, SeekFrom};
    use std::path::{Path, PathBuf};

    pub struct Image {
        path: PathBuf,
        bad: Vec<u32>,
    }

    impl Image {
        pub fn open(path: &Path) -> Result<Self> {
            let text = std::fs::read_to_string(path.with_extension("txt"))?;
            let bad = text
                .lines()
                .filter_map(|line| line.strip_prefix("bad "))
                .map(str::parse)
                .collect::<std::result::Result<_, _>>()?;
            Ok(Self { path: path.to_path_buf(), bad })
        }

        pub fn toc(&self) -> Result<Toc> {
            let text = std::fs::read_to_string(self.path.with_extension("txt"))?;
            let mut starts = text
                .lines()
                .filter(|line| !line.starts_with("bad "))
                .map(str::parse)
                .collect::<std::result::Result<Vec<u32>, _>>()?;
            let leadout_lba = starts.pop().ok_or("the pretend disc is empty")?;

            Ok(toc(&starts, leadout_lba, starts.len()))
        }

        pub fn read(&self, start: u32, sectors: u32) -> Result<Vec<u8>> {
            // a real drive has a limited speed too
            if let Ok(delay) = std::env::var("CD_RIPPER_TEST_DELAY_MS") {
                std::thread::sleep(std::time::Duration::from_millis(delay.parse()?));
            }
            if self.bad.iter().any(|bad| (start..start + sectors).contains(bad)) {
                return Err("the disc is scratched or dirty here".into());
            }

            let mut file = File::open(&self.path)?;
            file.seek(SeekFrom::Start(u64::from(start) * SECTOR_BYTES as u64))?;
            let mut sound = vec![0; sectors as usize * SECTOR_BYTES];
            file.read_exact(&mut sound)?;
            Ok(sound)
        }
    }

    // the tracks after the first `audio` ones hold data
    pub fn toc(starts: &[u32], leadout_lba: u32, audio: usize) -> Toc {
        let track = |(index, start): (usize, &u32)| Track {
            number: index as u8 + 1,
            start_lba: *start,
            start_msf: lba_to_msf(*start),
            is_audio: index < audio,
        };

        Toc {
            first_track: 1,
            last_track: starts.len() as u8,
            tracks: starts.iter().enumerate().map(track).collect(),
            leadout_lba,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // both examples are from https://musicbrainz.org/doc/Disc_ID_Calculation
    #[test]
    fn disc_id_matches_the_example_of_musicbrainz() {
        let starts = [0, 15213, 32164, 46442, 63264, 80339];
        let contents = Contents::new(&image::toc(&starts, 95312, 6)).unwrap();

        assert_eq!(contents.id, "49HHV7Eb8UKF3aQiNmu1GR8vKTY-");
        assert_eq!(contents.positions, "1 6 95462 150 15363 32314 46592 63414 80489");
        assert_eq!(contents.tracks[0].sectors, 15213);
        assert_eq!(contents.tracks[5].sectors, 95312 - 80339);
    }

    #[test]
    fn data_after_the_music_is_left_out() {
        let starts = [0, 13959, 33436, 52927, 65631, 77742, 99024, 125824];
        let contents = Contents::new(&image::toc(&starts, 200_000, 7)).unwrap();

        assert_eq!(contents.positions, "1 7 114574 150 14109 33586 53077 65781 77892 99174");
        assert_eq!(contents.tracks.len(), 7);
        assert_eq!(contents.tracks[6].sectors, 125_824 - 11_400 - 99_024);
    }

    #[test]
    fn a_data_disc_is_refused() {
        assert!(Contents::new(&image::toc(&[0], 1000, 0)).is_err());
    }
}
