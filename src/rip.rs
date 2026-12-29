/// copies the chosen tracks from the disc to files.
use crate::awake::Awake;
use crate::disc::{Contents, Disc, DiscTrack, SECTORS_PER_READ, Source};
use crate::encode::Format;
use crate::tags::{Album, TempFile};

use std::error::Error;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::thread::JoinHandle;

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

// sound that may wait for the encoders, in reads of a third of a second
const QUEUE: usize = 32;

pub struct Job {
    pub source: Source,
    pub contents: Contents,
    pub album: Album,
    pub art: Option<Vec<u8>>,
    /// The places of the chosen tracks in the list.
    pub chosen: Vec<usize>,
    pub formats: Vec<Format>,
    pub music: PathBuf,
    /// Leaves files alone that are already there.
    pub keep_existing: bool,
}

#[derive(Debug, PartialEq)]
pub enum TrackEvent {
    /// From 0 to 1.
    Progress(f32),
    /// The files of the track, whether they are new or were kept.
    Done(Vec<(Format, PathBuf)>),
    Failed(String),
}

pub type Stopper = Arc<AtomicBool>;

#[derive(Debug, PartialEq)]
pub enum Ending {
    Finished,
    Stopped,
    /// The rest of the tracks can't be ripped either.
    Failed(String),
}

enum TrackError {
    Stopped,
    // the disc can't be read here. the next track may be fine
    Unreadable(String),
    // the file can't be written. the next one can't either
    Unwritable(String),
}

/// Rips the tracks one by one. This takes minutes, so don't call it from the GUI.
pub fn run(job: &Job, stopper: &Stopper, mut report: impl FnMut(usize, TrackEvent)) -> Ending {
    let _awake = Awake::new();

    let disc = match open(job) {
        Ok(disc) => disc,
        Err(error) => return Ending::Failed(error.to_string()),
    };

    for &index in &job.chosen {
        match rip_track(job, &disc, index, stopper, &mut |part| {
            report(index, TrackEvent::Progress(part));
        }) {
            Ok(files) => report(index, TrackEvent::Done(files)),
            Err(TrackError::Stopped) => return Ending::Stopped,
            Err(TrackError::Unwritable(reason)) => {
                report(index, TrackEvent::Failed(reason.clone()));
                return Ending::Failed(reason);
            }
            Err(TrackError::Unreadable(reason)) => {
                report(index, TrackEvent::Failed(reason));
                // don't try every track of a disc that was taken out
                if let Err(error) = open(job) {
                    return Ending::Failed(error.to_string());
                }
            }
        }
    }

    Ending::Finished
}

// the names belong to the disc that was in the drive when Read CD was pressed
fn open(job: &Job) -> Result<Disc> {
    let gone = "the CD is not in the drive any more. Put it back, or press Read CD for another one";
    let disc = Disc::open(&job.source).map_err(|_| gone)?;
    if disc.contents().map_err(|_| gone)? != job.contents {
        return Err("there is another CD in the drive. Press Read CD first".into());
    }
    Ok(disc)
}

fn rip_track(
    job: &Job,
    disc: &Disc,
    index: usize,
    stopper: &Stopper,
    progress: &mut dyn FnMut(f32),
) -> std::result::Result<Vec<(Format, PathBuf)>, TrackError> {
    let track = &job.contents.tracks[index];
    let names = &job.album.tracks[index];
    let unwritable =
        |error: Box<dyn Error + Send + Sync>| TrackError::Unwritable(format!("could not save the file: {error}"));

    let files: Vec<(Format, PathBuf)> = job
        .formats
        .iter()
        .map(|format| (*format, job.album.path(&job.music, names, *format)))
        .collect();

    // a file is only seen under its own name once it is complete
    let mut writers = Vec::new();
    for (format, path) in &files {
        if job.keep_existing && path.exists() {
            continue;
        }
        if let Some(folder) = path.parent() {
            std::fs::create_dir_all(folder).map_err(|error| unwritable(error.into()))?;
        }
        let temp = TempFile::beside(path).map_err(unwritable)?;
        writers.push((*format, path, Writer::start(*format, temp)));
    }
    if writers.is_empty() {
        return Ok(files);
    }

    let read = read_track(disc, track, stopper, progress, |sound| {
        // a writer only hangs up after an error, which finish returns
        writers.iter().all(|(_, _, writer)| writer.sound.send(Arc::clone(&sound)).is_ok())
    });

    // wait for every writer, so that none is left with an open file
    let finished: Vec<_> = writers
        .into_iter()
        .map(|(format, path, writer)| (format, path, writer.finish()))
        .collect();
    read?;

    for (format, path, temp) in finished {
        let temp = temp.map_err(unwritable)?;
        job.album
            .write(&temp.0, format, names, job.art.as_deref())
            .and_then(|()| temp.move_to(path))
            .map_err(unwritable)?;
    }

    Ok(files)
}

// `write` returns false if there is no use in going on
fn read_track(
    disc: &Disc,
    track: &DiscTrack,
    stopper: &Stopper,
    progress: &mut dyn FnMut(f32),
    write: impl Fn(Arc<Vec<u8>>) -> bool,
) -> std::result::Result<(), TrackError> {
    let mut done = 0;

    while done < track.sectors {
        if stopper.load(Ordering::Relaxed) {
            return Err(TrackError::Stopped);
        }

        let sectors = SECTORS_PER_READ.min(track.sectors - done);
        let sound = disc
            .read(track.start + done, sectors)
            .map_err(|error| TrackError::Unreadable(error.to_string()))?;
        if !write(Arc::new(sound)) {
            break;
        }

        done += sectors;
        progress(done as f32 / track.sectors as f32);
    }

    Ok(())
}

// makes one file on a thread of its own, so that MP3 and FLAC are made at the same time
struct Writer {
    sound: SyncSender<Arc<Vec<u8>>>,
    thread: JoinHandle<Result<TempFile>>,
}

impl Writer {
    fn start(format: Format, temp: TempFile) -> Self {
        let (sound, receiver) = sync_channel::<Arc<Vec<u8>>>(QUEUE);

        let thread = std::thread::spawn(move || {
            let mut encoder = format.start(&temp.0)?;
            for sound in receiver {
                encoder.write(&sound)?;
            }
            encoder.finish()?;
            Ok(temp)
        });

        Self { sound, thread }
    }

    fn finish(self) -> Result<TempFile> {
        // this ends the loop in the thread
        drop(self.sound);
        self.thread.join().unwrap_or_else(|_| Err("the encoder crashed".into()))
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::disc::SECTOR_BYTES;
    use crate::tags::TrackNames;
    use id3::TagLike;

    use std::path::Path;

    /// A folder that is removed when the test ends. It has a pretend disc in it.
    pub struct TestDisc(pub PathBuf);

    impl TestDisc {
        // three tracks of about 6, 4 and 2 seconds
        const STARTS: [u32; 4] = [0, 451, 760, 910];

        pub fn new(name: &str, extra: &str) -> Self {
            let folder =
                std::env::temp_dir().join(format!("cd-ripper-{}-{name}", std::process::id()));
            std::fs::create_dir_all(&folder).unwrap();

            // a tone in the left channel and a noise in the right, so that a mix-up is noticed
            let mut noise = 1u32;
            let samples = 910 * SECTOR_BYTES / 4;
            let sound: Vec<u8> = (0..samples)
                .flat_map(|i| {
                    let tone = ((i as f64 * 0.0627).sin() * 12_000.0) as i16;
                    noise = noise.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    let noise = (noise >> 20) as i16 - 2048;
                    [tone.to_le_bytes(), noise.to_le_bytes()].concat()
                })
                .collect();
            std::fs::write(folder.join("disc.pcm"), sound).unwrap();

            let starts: String = Self::STARTS.iter().map(|start| format!("{start}\n")).collect();
            std::fs::write(folder.join("disc.txt"), starts + extra).unwrap();
            Self(folder)
        }

        pub fn source(&self) -> Source {
            Source::Image(self.0.join("disc.pcm"))
        }

        pub fn music(&self) -> PathBuf {
            self.0.join("Music")
        }

        pub fn sound(&self, track: usize) -> Vec<u8> {
            let sound = std::fs::read(self.0.join("disc.pcm")).unwrap();
            let sector = |i: usize| Self::STARTS[i] as usize * SECTOR_BYTES;
            sound[sector(track)..sector(track + 1)].to_vec()
        }

        fn job(&self, formats: &[Format]) -> Job {
            let contents = Disc::open(&self.source()).unwrap().contents().unwrap();
            Job {
                source: self.source(),
                contents,
                album: album(),
                art: Some(art(50)),
                chosen: vec![0, 1, 2],
                formats: formats.to_vec(),
                music: self.music(),
                keep_existing: false,
            }
        }
    }

    impl Drop for TestDisc {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    pub fn album() -> Album {
        let track = |number, title: &str, artist: &str| TrackNames {
            number,
            title: title.to_string(),
            artist: artist.to_string(),
        };
        Album {
            title: "Test Album".to_string(),
            artist: "The Testers".to_string(),
            year: "1994".to_string(),
            genre: "Jazz".to_string(),
            disc: "1/2".to_string(),
            tracks: vec![track(1, "Öne", ""), track(2, "Two", "Guest"), track(3, "Three", "")],
        }
    }

    // a small grey JPEG
    pub fn art(shade: u8) -> Vec<u8> {
        let mut jpeg = std::io::Cursor::new(Vec::new());
        image::GrayImage::from_pixel(8, 8, image::Luma([shade]))
            .write_to(&mut jpeg, image::ImageFormat::Jpeg)
            .unwrap();
        jpeg.into_inner()
    }

    fn run_quietly(job: &Job) -> (Ending, Vec<(usize, TrackEvent)>) {
        let mut events = Vec::new();
        let ending = run(job, &Stopper::default(), |index, event| {
            if !matches!(event, TrackEvent::Progress(_)) {
                events.push((index, event));
            }
        });
        (ending, events)
    }

    // decodes with ffmpeg, which shares no code with this app. None if it isn't installed
    fn decode(path: &Path) -> Option<Vec<u8>> {
        let output = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(path)
            .args(["-map", "0:a", "-f", "s16le", "-"])
            .output()
            .ok()?;
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stderr), "");
        Some(output.stdout)
    }

    fn files_in(folder: &Path) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(folder)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn makes_both_formats_with_tags() {
        let disc = TestDisc::new("both", "");
        let job = disc.job(&[Format::Mp3, Format::Flac]);

        let (ending, events) = run_quietly(&job);
        assert_eq!(ending, Ending::Finished);
        assert_eq!(events.len(), 3);

        let folder = disc.music().join("The Testers").join("Test Album");
        assert_eq!(
            files_in(&folder),
            [
                "1-01 Öne.flac",
                "1-01 Öne.mp3",
                "1-02 Two.flac",
                "1-02 Two.mp3",
                "1-03 Three.flac",
                "1-03 Three.mp3"
            ]
        );

        for (index, name) in ["1-01 Öne", "1-02 Two", "1-03 Three"].iter().enumerate() {
            let sound = disc.sound(index);
            if let Some(flac) = decode(&folder.join(format!("{name}.flac"))) {
                assert!(flac == sound, "the FLAC of {name} is not an exact copy");
            }
            if let Some(mp3) = decode(&folder.join(format!("{name}.mp3"))) {
                assert_eq!(mp3.len(), sound.len(), "the MP3 of {name} has another length");
                assert!(difference(&mp3, &sound) < 200.0);
            }
        }

        let mp3 = id3::Tag::read_from_path(folder.join("1-02 Two.mp3")).unwrap();
        assert_eq!(mp3.version(), id3::Version::Id3v23);
        for (id, value) in [
            ("TIT2", "Two"),
            ("TPE1", "Guest"),
            ("TPE2", "The Testers"),
            ("TALB", "Test Album"),
            ("TYER", "1994"),
            ("TCON", "Jazz"),
            ("TRCK", "2/3"),
            ("TPOS", "1/2"),
        ] {
            assert_eq!(mp3.text_for_frame_id(id), Some(value), "{id}");
        }
        assert_eq!(mp3.pictures().next().unwrap().data, art(50));

        let flac = metaflac::Tag::read_from_path(folder.join("1-01 Öne.flac")).unwrap();
        for (key, value) in [
            ("TITLE", "Öne"),
            ("ARTIST", "The Testers"),
            ("ALBUMARTIST", "The Testers"),
            ("DATE", "1994"),
            ("TRACKNUMBER", "1"),
            ("TRACKTOTAL", "3"),
            ("DISCNUMBER", "1"),
            ("DISCTOTAL", "2"),
        ] {
            let found: Vec<_> = flac.get_vorbis(key).unwrap().collect();
            assert_eq!(found, [value], "{key}");
        }
        assert_eq!(flac.pictures().next().unwrap().data, art(50));
    }

    // the average difference between samples. it is large if the sound is shifted by even a little
    fn difference(a: &[u8], b: &[u8]) -> f64 {
        let samples = |bytes: &[u8]| -> Vec<f64> {
            bytes
                .chunks_exact(2)
                .map(|bytes| f64::from(i16::from_le_bytes([bytes[0], bytes[1]])))
                .collect()
        };
        let (a, b) = (samples(a), samples(b));
        a.iter().zip(&b).map(|(a, b)| (a - b).abs()).sum::<f64>() / a.len() as f64
    }

    #[test]
    fn a_scratch_only_loses_its_own_track() {
        let disc = TestDisc::new("scratch", "bad 500\n");
        let (ending, events) = run_quietly(&disc.job(&[Format::Mp3, Format::Flac]));

        assert_eq!(ending, Ending::Finished);
        assert!(matches!(events[0], (0, TrackEvent::Done(_))));
        assert!(matches!(events[1], (1, TrackEvent::Failed(_))));
        assert!(matches!(events[2], (2, TrackEvent::Done(_))));

        // nothing is left of the bad track, not even a temporary file
        let names = files_in(&disc.music().join("The Testers").join("Test Album"));
        assert_eq!(names.len(), 4, "{names:?}");
    }

    #[test]
    fn stop_leaves_no_half_files() {
        let disc = TestDisc::new("stop", "");
        let stopper = Stopper::default();

        let ending = run(&disc.job(&[Format::Mp3]), &stopper, |index, event| {
            if index == 1 && matches!(event, TrackEvent::Progress(_)) {
                stopper.store(true, Ordering::Relaxed);
            }
        });

        assert_eq!(ending, Ending::Stopped);
        let names = files_in(&disc.music().join("The Testers").join("Test Album"));
        assert_eq!(names, ["1-01 Öne.mp3"]);
    }

    #[test]
    fn another_disc_is_not_ripped_with_these_names() {
        let disc = TestDisc::new("swapped", "");
        let job = disc.job(&[Format::Mp3]);
        std::fs::write(disc.0.join("disc.txt"), "0\n450\n910\n").unwrap();

        let (ending, _) = run_quietly(&job);
        assert!(matches!(ending, Ending::Failed(reason) if reason.contains("another CD")));
        assert!(!disc.music().exists());
    }

    #[test]
    fn existing_files_are_kept_or_replaced() {
        let disc = TestDisc::new("existing", "");
        let mut job = disc.job(&[Format::Mp3]);
        job.chosen = vec![2];
        let path = job.album.path(&job.music, &job.album.tracks[2], Format::Mp3);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "mine").unwrap();

        job.keep_existing = true;
        assert_eq!(run_quietly(&job).0, Ending::Finished);
        assert_eq!(std::fs::read(&path).unwrap(), b"mine");

        job.keep_existing = false;
        assert_eq!(run_quietly(&job).0, Ending::Finished);
        assert!(std::fs::read(&path).unwrap().starts_with(b"ID3"));
    }

    #[test]
    fn a_folder_that_cannot_be_written_ends_the_rip() {
        let disc = TestDisc::new("unwritable", "");
        // a file where the folder should be
        std::fs::write(disc.music(), "").unwrap();

        let (ending, events) = run_quietly(&disc.job(&[Format::Mp3]));
        assert!(matches!(ending, Ending::Failed(_)));
        assert_eq!(events.len(), 1);
    }

    #[test]
    fn new_tags_keep_the_sound_and_the_tags_of_other_programs() {
        let disc = TestDisc::new("update", "");
        let mut job = disc.job(&[Format::Mp3, Format::Flac]);
        job.chosen = vec![2];
        run_quietly(&job);

        for format in [Format::Mp3, Format::Flac] {
            let track = &mut job.album.tracks[2];
            track.title = "Three".to_string();
            let path = job.album.path(&job.music, &job.album.tracks[2], format);
            let before = decode(&path);

            // as the BPM Analyser does
            if format == Format::Mp3 {
                let mut tag = id3::Tag::read_from_path(&path).unwrap();
                tag.set_text("TBPM", "120");
                tag.write_to_path(&path, tag.version()).unwrap();
            }

            job.album.tracks[2].title = "New title".to_string();
            job.album.update(&path, format, &job.album.tracks[2], Some(&art(200))).unwrap();

            assert_eq!(decode(&path), before);
            if format == Format::Mp3 {
                let tag = id3::Tag::read_from_path(&path).unwrap();
                assert_eq!(tag.title(), Some("New title"));
                assert_eq!(tag.text_for_frame_id("TBPM"), Some("120"));
                let pictures: Vec<_> = tag.pictures().map(|picture| picture.data.clone()).collect();
                assert_eq!(pictures, [art(200)]);
            } else {
                let tag = metaflac::Tag::read_from_path(&path).unwrap();
                let titles: Vec<_> = tag.get_vorbis("TITLE").unwrap().collect();
                assert_eq!(titles, ["New title"]);
                assert_eq!(tag.pictures().count(), 1);
            }
        }
    }
}
