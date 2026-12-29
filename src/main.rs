// Windows would otherwise open a terminal window beside the app
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

/// copies the tracks of an audio CD to MP3 or FLAC files.
///
/// Read CD lists the tracks and finds their names and the album art on MusicBrainz. everything can be
/// changed before Rip makes the files. Save tags writes later changes into the files that were made.
mod artwork;
mod awake;
mod disc;
mod encode;
mod lookup;
mod rip;
mod tags;

use disc::{Contents, FindError, Source};
use encode::Format;
use lookup::{Choice, Found, Lookup, LookupError};
use rip::{Ending, Stopper, TrackEvent};
use tags::{Album, TrackNames};

use eframe::{egui, icon_data};

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::Duration;

const APP_NAME: &str = "CD Ripper";
const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
// names the folder in which the settings are kept
const APP_ID: &str = "cd-ripper";

const MUSIC_KEY: &str = "music_folder";
const FORMAT_KEY: &str = "format";

const START_MESSAGE: &str = "Put in an audio CD and press Read CD";

const BORDER_WIDTH_LARGE: f32 = 5.0;
const BORDER_WIDTH_NORMAL: f32 = 1.0;

// change this to make all of the text larger or smaller. the rest of the window scales with it
const DEFAULT_FONT_SIZE: f32 = 12.5;

// sizes below were chosen for 12.5 point text
const FONT_SCALE: f32 = DEFAULT_FONT_SIZE / 12.5;

const TEXT_BOX_HEIGHT: f32 = 20.0 * FONT_SCALE;
const TEXT_BOX_MARGIN: egui::Margin = egui::Margin::symmetric(4, 2);
const ROW_SPACING: f32 = 6.0;
const LABEL_WIDTH: f32 = 85.0 * FONT_SCALE;

// the artwork is as tall as the five rows of fields beside it
const ARTWORK_SIZE: f32 = 5.0 * TEXT_BOX_HEIGHT + 4.0 * ROW_SPACING;

// the columns of the track list. the title and artist share the rest
const TICK_WIDTH: f32 = 22.0 * FONT_SCALE;
const NUMBER_WIDTH: f32 = 24.0 * FONT_SCALE;
const LENGTH_WIDTH: f32 = 45.0 * FONT_SCALE;
const STATUS_WIDTH: f32 = 90.0 * FONT_SCALE;

const WINDOW_SIZE: egui::Vec2 = egui::vec2(900.0 * FONT_SCALE, 720.0 * FONT_SCALE);
const MIN_WINDOW_SIZE: egui::Vec2 = egui::vec2(700.0 * FONT_SCALE, 480.0 * FONT_SCALE);

// space between the window edge and its content
const CONTENT_PADDING: i8 = 16;

// space around the text in every button
const BUTTON_PADDING: egui::Vec2 = egui::vec2(16.0, 8.0);

// the buttons at the top are the same size
const TOP_BUTTON_SIZE: egui::Vec2 = egui::vec2(110.0 * FONT_SCALE, 30.0 * FONT_SCALE);
const TOP_BUTTON_SPACING: f32 = 8.0;

// the window is always dark, whichever colours macOS or Windows is set to. these are the colours of
// the BPM Analyser
const BACKGROUND_COLOUR: egui::Color32 = egui::Color32::from_gray(30);
const DROP_BACKGROUND_COLOUR: egui::Color32 = egui::Color32::from_rgb(40, 60, 100);
const SELECTED_ROW_COLOUR: egui::Color32 = egui::Color32::from_rgb(0, 92, 128);
const TEXT_COLOUR: egui::Color32 = egui::Color32::from_gray(225);
const STRONG_TEXT_COLOUR: egui::Color32 = egui::Color32::WHITE;
const ERROR_COLOUR: egui::Color32 = egui::Color32::LIGHT_RED;
const DONE_COLOUR: egui::Color32 = egui::Color32::LIGHT_GREEN;
const NOTE_COLOUR: egui::Color32 = egui::Color32::from_rgb(0, 212, 255);

#[derive(Clone, Copy, Debug, PartialEq)]
enum SaveAs {
    Mp3,
    Flac,
    Both,
}

impl SaveAs {
    const ALL: [Self; 3] = [Self::Mp3, Self::Flac, Self::Both];

    fn name(self) -> &'static str {
        match self {
            Self::Mp3 => "MP3",
            Self::Flac => "FLAC",
            Self::Both => "Both",
        }
    }

    fn hint(self) -> &'static str {
        match self {
            Self::Mp3 => "320 kbps. Works in the Lyrics Player, Lyrics Sync and BPM Analyser",
            Self::Flac => "An exact copy of the sound, in a file two to three times as large",
            Self::Both => "An MP3 and a FLAC of each track, side by side",
        }
    }

    fn formats(self) -> Vec<Format> {
        match self {
            Self::Mp3 => vec![Format::Mp3],
            Self::Flac => vec![Format::Flac],
            Self::Both => vec![Format::Mp3, Format::Flac],
        }
    }
}

// what came back from MusicBrainz for the chosen release
struct Names {
    album: Album,
    // None if there is no cover. the error says why it could not be fetched
    art: Result<Option<Vec<u8>>, String>,
}

// results of the background threads. the number says which job they belong to, so that the result of a
// job that was replaced can be ignored
enum Event {
    // None means the picker was closed without choosing anything
    FolderPicked(Option<PathBuf>),
    ArtPicked(Option<PathBuf>),
    ArtReady(Result<Vec<u8>, String>),
    DiscRead(u64, Result<(Source, Contents), FindError>),
    Found(u64, Result<Found, LookupError>),
    Named(u64, Result<Box<Names>, LookupError>),
    Track(u64, usize, TrackEvent),
    RipEnded(u64, Ending),
    TagsSaved(u64, Vec<String>),
}

// only one of these runs at a time
enum Job {
    Reading,
    LookingUp,
    Ripping {
        stopper: Stopper,
        thread: JoinHandle<()>,
        // files that were already there are left alone, so they don't get the new names
        skipping: bool,
    },
    SavingTags(JoinHandle<()>),
}

// something that would lose work, so the user is asked first
#[derive(Clone, Debug, PartialEq)]
enum Question {
    ReadDisc,
    // this many files are already there
    Replace(usize),
    CloseUnsaved,
    CloseRipping,
}

#[derive(Clone, Debug, PartialEq)]
enum Status {
    Waiting,
    Ripping(f32),
    Done,
    Failed(String),
}

struct Row {
    chosen: bool,
    status: Status,
    // the files that Save tags changes
    files: Vec<(Format, PathBuf)>,
}

struct Art {
    jpeg: Vec<u8>,
    texture: egui::TextureHandle,
    // the user chose it, so a lookup must not replace it
    own: bool,
}

struct LoadedDisc {
    source: Source,
    contents: Contents,
    album: Album,
    rows: Vec<Row>,
    art: Option<Art>,
    // changed by the user, and not in any file yet
    edited: bool,
    // the album or its artist was typed, so Look up searches for them
    typed_album: bool,
}

// the window for choosing between releases
struct Chooser {
    found: Found,
    selected: usize,
}

struct MyApp {
    message: String,
    message_is_error: bool,

    sender: mpsc::Sender<Event>,
    receiver: mpsc::Receiver<Event>,

    picking: bool,
    job: Option<Job>,
    job_id: u64,

    music: PathBuf,
    save_as: SaveAs,

    disc: Option<LoadedDisc>,
    chooser: Option<Chooser>,
    question: Option<Question>,
    // the user agreed to close
    closing: bool,
}

fn main() -> Result<(), eframe::Error> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size(WINDOW_SIZE)
            .with_min_inner_size(MIN_WINDOW_SIZE)
            .with_icon(load_icon())
            .with_app_id(APP_ID),
        persist_window: false,
        ..Default::default()
    };

    eframe::run_native(
        &format!("{APP_NAME} v{APP_VERSION}"),
        options,
        Box::new(|cc| {
            apply_style(&cc.egui_ctx);

            let mut app = MyApp::default();
            if let Some(storage) = cc.storage {
                if let Some(folder) = storage.get_string(MUSIC_KEY) {
                    app.music = PathBuf::from(folder);
                }
                let format = storage.get_string(FORMAT_KEY).unwrap_or_default();
                if let Some(saved) = SaveAs::ALL.into_iter().find(|save_as| save_as.name() == format)
                {
                    app.save_as = saved;
                }
            }

            Ok(Box::new(app))
        }),
    )
}

// set the colours, text size and button padding for the whole window
fn apply_style(ctx: &egui::Context) {
    // By default egui follows the system, which puts dark text on our dark background in light mode
    ctx.set_theme(egui::Theme::Dark);

    ctx.all_styles_mut(|style| {
        for font in style.text_styles.values_mut() {
            font.size *= FONT_SCALE;
        }

        style.spacing.button_padding = BUTTON_PADDING;
        // Keep the scroll bars visible instead of only showing them on hover
        style.spacing.scroll = egui::style::ScrollStyle::solid();

        let visuals = &mut style.visuals;

        visuals.panel_fill = BACKGROUND_COLOUR;
        visuals.selection.bg_fill = SELECTED_ROW_COLOUR;
        visuals.selection.stroke.color = STRONG_TEXT_COLOUR;

        // Labels and headings, then buttons and text boxes
        visuals.widgets.noninteractive.fg_stroke.color = TEXT_COLOUR;
        visuals.widgets.inactive.fg_stroke.color = TEXT_COLOUR;
        visuals.widgets.active.fg_stroke.color = STRONG_TEXT_COLOUR;
    });
}

// the png is embedded in the executable at compile time. there is no runtime dependency
fn load_icon() -> egui::IconData {
    // a Mac app made by build-mac.sh has its own icon, which macOS rounds to match the others. an
    // icon set here would replace it. empty data leaves it alone
    let in_mac_app = cfg!(target_os = "macos")
        && std::env::current_exe().is_ok_and(|path| {
            path.parent().is_some_and(|folder| folder.ends_with("Contents/MacOS"))
        });
    if in_mac_app {
        return egui::IconData::default();
    }

    icon_data::from_png_bytes(include_bytes!("../assets/cd-ripper.png"))
        .expect("Failed to load application icon")
}

fn minutes(duration: Duration) -> String {
    let seconds = duration.as_secs_f64().round() as u64;
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

fn count(number: usize, thing: &str) -> String {
    format!("{number} {thing}{}", if number == 1 { "" } else { "s" })
}

impl LoadedDisc {
    fn new(source: Source, contents: Contents) -> Self {
        let tracks = contents
            .tracks
            .iter()
            .map(|track| TrackNames {
                number: track.number,
                title: format!("Track {}", track.number),
                artist: String::new(),
            })
            .collect();
        let rows = contents
            .tracks
            .iter()
            .map(|_| Row { chosen: true, status: Status::Waiting, files: Vec::new() })
            .collect();

        Self {
            source,
            contents,
            album: Album { tracks, ..Default::default() },
            rows,
            art: None,
            edited: false,
            typed_album: false,
        }
    }

    fn has_files(&self) -> bool {
        self.rows.iter().any(|row| !row.files.is_empty())
    }
}

impl Default for MyApp {
    fn default() -> Self {
        let (sender, receiver) = mpsc::channel();

        Self {
            message: START_MESSAGE.to_string(),
            message_is_error: false,
            sender,
            receiver,
            picking: false,
            job: None,
            job_id: 0,
            music: dirs::audio_dir()
                .or_else(|| dirs::home_dir().map(|home| home.join("Music")))
                .unwrap_or_default(),
            // the other apps only open MP3s
            save_as: SaveAs::Mp3,
            disc: None,
            chooser: None,
            question: None,
            closing: false,
        }
    }
}

impl MyApp {
    fn say(&mut self, message: impl Into<String>) {
        self.message = message.into();
        self.message_is_error = false;
    }

    fn say_error(&mut self, message: impl Into<String>) {
        self.message = message.into();
        self.message_is_error = true;
    }

    fn is_ripping(&self) -> bool {
        matches!(self.job, Some(Job::Ripping { .. }))
    }

    fn has_unsaved_edits(&self) -> bool {
        self.disc.as_ref().is_some_and(|disc| disc.edited)
    }

    // runs work in the background. the results of older jobs are ignored from here on
    fn start(
        &mut self,
        ctx: &egui::Context,
        work: impl FnOnce(u64, &dyn Fn(Event)) + Send + 'static,
    ) -> JoinHandle<()> {
        self.job_id += 1;
        let id = self.job_id;
        let sender = self.sender.clone();
        let ctx = ctx.clone();

        std::thread::spawn(move || {
            work(id, &|event| {
                let _ = sender.send(event);
                ctx.request_repaint();
            });
        })
    }

    // ------------------------------------------
    // Read CD
    // ------------------------------------------

    fn request_read(&mut self, ctx: &egui::Context) {
        if self.has_unsaved_edits() {
            self.question = Some(Question::ReadDisc);
        } else {
            self.read(ctx);
        }
    }

    fn read(&mut self, ctx: &egui::Context) {
        self.start(ctx, |id, send| send(Event::DiscRead(id, disc::find())));
        self.job = Some(Job::Reading);
    }

    fn receive_disc(
        &mut self,
        ctx: &egui::Context,
        result: Result<(Source, Contents), FindError>,
    ) {
        match result {
            Ok((source, contents)) => {
                self.disc = Some(LoadedDisc::new(source, contents));
                self.look_up(ctx);
            }
            Err(error) => self.say_error(error.to_string()),
        }
    }

    // ------------------------------------------
    // Look up
    // ------------------------------------------

    // goes by the names if they were typed, and otherwise by the disc
    fn look_up(&mut self, ctx: &egui::Context) {
        let Some(disc) = &self.disc else {
            self.say(START_MESSAGE);
            return;
        };

        let contents = disc.contents.clone();
        let artist = disc.album.artist.trim().to_string();
        let title = disc.album.title.trim().to_string();
        let by_name = disc.typed_album && !(artist.is_empty() && title.is_empty());

        self.start(ctx, move |id, send| {
            let lookup = Lookup::new();
            let found = if by_name {
                lookup.by_name(&artist, &title, &contents)
            } else {
                lookup.by_disc(&contents)
            };
            send(Event::Found(id, found));
        });
        self.say("Looking for the names of the tracks");
        self.job = Some(Job::LookingUp);
    }

    fn receive_releases(&mut self, ctx: &egui::Context, result: Result<Found, LookupError>) {
        match result {
            // one similar album is still a choice, because it can be the wrong one
            Ok(Found { choices, exact: true }) if choices.len() == 1 => {
                self.use_release(ctx, choices[0].clone());
            }
            Ok(found) => {
                self.say("Choose the album");
                self.chooser = Some(Chooser { found, selected: 0 });
            }
            Err(error @ LookupError::NotFound) => self.say_error(format!(
                "{error}. Type the artist and album and press Look up, or type all of the names yourself"
            )),
            Err(error) => self.say_error(error.to_string()),
        }
    }

    fn use_release(&mut self, ctx: &egui::Context, choice: Choice) {
        let Some(disc) = &self.disc else {
            return;
        };
        let contents = disc.contents.clone();

        self.start(ctx, move |id, send| {
            let lookup = Lookup::new();
            let names = lookup.album(&choice, &contents).map(|album| {
                let art = match lookup.cover(&choice) {
                    Ok(Some(image)) => {
                        artwork::prepare(&image).map(Some).map_err(|error| error.to_string())
                    }
                    Ok(None) => Ok(None),
                    Err(error) => Err(error.to_string()),
                };
                Box::new(Names { album, art })
            });
            send(Event::Named(id, names));
        });
        self.say("Getting the names and the album art");
        self.job = Some(Job::LookingUp);
    }

    fn receive_names(&mut self, ctx: &egui::Context, result: Result<Box<Names>, LookupError>) {
        let Some(disc) = &mut self.disc else {
            return;
        };
        let names = match result {
            Ok(names) => *names,
            Err(error) => {
                self.say_error(error.to_string());
                return;
            }
        };

        disc.album = names.album;
        disc.typed_album = false;
        // files that were already made still have the old names
        disc.edited = disc.has_files();

        if disc.art.as_ref().is_none_or(|art| !art.own) {
            disc.art = None;
            let problem = match names.art {
                Ok(Some(jpeg)) => self.set_art(ctx, jpeg, false).err(),
                Ok(None) => Some("no one has added it yet".to_string()),
                Err(error) => Some(error),
            };
            if let Some(problem) = problem {
                self.say(format!(
                    "Found the names, but not the album art: {problem}. You can drop an image on the window"
                ));
                return;
            }
        }

        self.say("Check the names, then press Rip");
    }

    // ------------------------------------------
    // Album art
    // ------------------------------------------

    fn set_art(&mut self, ctx: &egui::Context, jpeg: Vec<u8>, own: bool) -> Result<(), String> {
        let Some(disc) = &mut self.disc else {
            return Ok(());
        };
        let image = artwork::thumbnail(&jpeg).map_err(|error| error.to_string())?;
        let size = [image.width() as usize, image.height() as usize];
        let image = egui::ColorImage::from_rgba_unmultiplied(size, &image);
        let texture = ctx.load_texture("artwork", image, egui::TextureOptions::LINEAR);

        disc.art = Some(Art { jpeg, texture, own });
        Ok(())
    }

    fn load_art(&mut self, ctx: &egui::Context, path: PathBuf) {
        if self.disc.is_none() {
            self.say_error("Press Read CD before you add the album art");
            return;
        }
        if self.job.is_some() {
            self.say_error("Wait until this is finished before you change the album art");
            return;
        }

        let sender = self.sender.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let jpeg = std::fs::read(&path)
                .map_err(|error| error.to_string())
                .and_then(|bytes| artwork::prepare(&bytes).map_err(|error| error.to_string()));
            let _ = sender.send(Event::ArtReady(jpeg));
            ctx.request_repaint();
        });
    }

    fn receive_art(&mut self, ctx: &egui::Context, jpeg: Result<Vec<u8>, String>) {
        match jpeg.and_then(|jpeg| self.set_art(ctx, jpeg, true)) {
            Ok(()) => {
                if let Some(disc) = &mut self.disc {
                    disc.edited = true;
                    let next = if disc.has_files() { "Save tags" } else { "Rip" };
                    self.say(format!("New album art. Press {next} to use it"));
                }
            }
            Err(error) => self.say_error(format!("Could not use that image: {error}")),
        }
    }

    // ------------------------------------------
    // Pickers
    // ------------------------------------------

    fn pick(
        &mut self,
        ctx: &egui::Context,
        dialog: impl Future<Output = Option<rfd::FileHandle>> + Send + 'static,
        event: fn(Option<PathBuf>) -> Event,
    ) {
        self.picking = true;

        let sender = self.sender.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let path = pollster::block_on(dialog).map(|file| file.path().to_path_buf());
            let _ = sender.send(event(path));
            ctx.request_repaint();
        });
    }

    // macOS needs a dialog to be created on the main thread, so only the waiting is done in the
    // background
    fn pick_folder(&mut self, ctx: &egui::Context, window: &eframe::Frame) {
        let dialog = rfd::AsyncFileDialog::new()
            .set_title("Choose the music folder")
            .set_directory(&self.music)
            .set_parent(window)
            .pick_folder();
        self.pick(ctx, dialog, Event::FolderPicked);
    }

    fn pick_art(&mut self, ctx: &egui::Context, window: &eframe::Frame) {
        let dialog = rfd::AsyncFileDialog::new()
            .set_title("Choose the album art")
            .add_filter("Images", &["jpg", "jpeg", "png", "webp", "gif", "bmp", "tif", "tiff"])
            .set_parent(window)
            .pick_file();
        self.pick(ctx, dialog, Event::ArtPicked);
    }

    // ------------------------------------------
    // Rip
    // ------------------------------------------

    fn request_rip(&mut self, ctx: &egui::Context) {
        let Some(disc) = &self.disc else {
            self.say(START_MESSAGE);
            return;
        };
        if disc.rows.iter().all(|row| !row.chosen) {
            self.say_error("Tick the tracks that you want to rip");
            return;
        }

        let existing = disc
            .rows
            .iter()
            .zip(&disc.album.tracks)
            .filter(|(row, _)| row.chosen)
            .flat_map(|(_, track)| {
                let formats = self.save_as.formats();
                formats.into_iter().map(move |format| (track, format))
            })
            .filter(|(track, format)| disc.album.path(&self.music, track, *format).exists())
            .count();

        if existing > 0 {
            self.question = Some(Question::Replace(existing));
        } else {
            self.rip(ctx, false);
        }
    }

    // `skipping` leaves files alone that are already there
    fn rip(&mut self, ctx: &egui::Context, skipping: bool) {
        let Some(disc) = &mut self.disc else {
            return;
        };

        let chosen: Vec<usize> =
            disc.rows.iter().enumerate().filter(|(_, row)| row.chosen).map(|(i, _)| i).collect();
        for &index in &chosen {
            disc.rows[index].status = Status::Waiting;
        }

        let job = rip::Job {
            source: disc.source.clone(),
            contents: disc.contents.clone(),
            album: disc.album.clone(),
            art: disc.art.as_ref().map(|art| art.jpeg.clone()),
            chosen,
            formats: self.save_as.formats(),
            music: self.music.clone(),
            keep_existing: skipping,
        };
        let stopper = Stopper::default();
        let thread_stopper = stopper.clone();

        let thread = self.start(ctx, move |id, send| {
            let ending = rip::run(&job, &thread_stopper, |index, event| {
                send(Event::Track(id, index, event));
            });
            send(Event::RipEnded(id, ending));
        });
        self.say("Ripping. The names can be changed again when it is finished");
        self.job = Some(Job::Ripping { stopper, thread, skipping });
    }

    fn receive_track(&mut self, index: usize, event: TrackEvent) {
        let Some(row) = self.disc.as_mut().and_then(|disc| disc.rows.get_mut(index)) else {
            return;
        };

        match event {
            TrackEvent::Progress(part) => row.status = Status::Ripping(part),
            TrackEvent::Failed(reason) => row.status = Status::Failed(reason),
            TrackEvent::Done(files) => {
                row.status = Status::Done;
                // a retry then only does the tracks that failed
                row.chosen = false;
                for file in files {
                    if !row.files.contains(&file) {
                        row.files.push(file);
                    }
                }
            }
        }
    }

    fn receive_ending(&mut self, ending: Ending, skipped: bool) {
        let Some(disc) = &mut self.disc else {
            return;
        };

        let mut done = 0;
        let mut failed = Vec::new();
        for (row, track) in disc.rows.iter_mut().zip(&disc.album.tracks) {
            match &row.status {
                Status::Done => done += 1,
                Status::Failed(_) => failed.push(track.number.to_string()),
                Status::Ripping(_) => row.status = Status::Waiting,
                Status::Waiting => {}
            }
        }
        if done == disc.rows.len() && !skipped {
            disc.edited = false;
        }

        let album = disc.album.tracks.first().and_then(|track| {
            let path = disc.album.path(&self.music, track, Format::Mp3);
            path.parent().map(|folder| folder.display().to_string())
        });
        let album = album.unwrap_or_default();

        match ending {
            Ending::Finished if failed.is_empty() => {
                self.say(format!("Finished. {} in {album}", count(done, "track")));
            }
            Ending::Finished => self.say_error(format!(
                "Could not read track {}. Clean the CD and press Rip to try again",
                failed.join(", ")
            )),
            Ending::Stopped => {
                self.say(format!("Stopped. {} finished", count(done, "track")));
            }
            Ending::Failed(reason) => self.say_error(format!("Ripping stopped: {reason}")),
        }
    }

    // ------------------------------------------
    // Save tags
    // ------------------------------------------

    fn save_tags(&mut self, ctx: &egui::Context) {
        let Some(disc) = &self.disc else {
            return;
        };

        let album = disc.album.clone();
        let art = disc.art.as_ref().map(|art| art.jpeg.clone());
        let files: Vec<_> = disc.rows.iter().map(|row| row.files.clone()).collect();

        let thread = self.start(ctx, move |id, send| {
            let mut problems = Vec::new();
            for (track, files) in album.tracks.iter().zip(&files) {
                for (format, path) in files {
                    if let Err(error) = album.update(path, *format, track, art.as_deref()) {
                        let name = path.file_name().unwrap_or_default().to_string_lossy();
                        problems.push(format!("{name}: {error}"));
                    }
                }
            }
            send(Event::TagsSaved(id, problems));
        });
        self.job = Some(Job::SavingTags(thread));
    }

    fn receive_saved(&mut self, problems: &[String]) {
        match problems {
            [] => {
                if let Some(disc) = &mut self.disc {
                    disc.edited = false;
                }
                self.say("Saved the tags. The files keep the names they were made with");
            }
            [first, rest @ ..] => {
                let more = match rest.len() {
                    0 => String::new(),
                    more => format!(" (and {more} more)"),
                };
                self.say_error(format!("Could not save the tags of {first}{more}"));
            }
        }
    }

    // ------------------------------------------
    // Background results
    // ------------------------------------------

    fn receive_events(&mut self, ctx: &egui::Context) {
        while let Ok(event) = self.receiver.try_recv() {
            match event {
                Event::FolderPicked(path) => {
                    self.picking = false;
                    if let Some(path) = path {
                        self.music = path;
                    }
                }
                Event::ArtPicked(path) => {
                    self.picking = false;
                    if let Some(path) = path {
                        self.load_art(ctx, path);
                    }
                }
                Event::ArtReady(jpeg) => self.receive_art(ctx, jpeg),
                Event::DiscRead(id, result) if id == self.job_id => {
                    self.job = None;
                    self.receive_disc(ctx, result);
                }
                Event::Found(id, result) if id == self.job_id => {
                    self.job = None;
                    self.receive_releases(ctx, result);
                }
                Event::Named(id, result) if id == self.job_id => {
                    self.job = None;
                    self.receive_names(ctx, result);
                }
                Event::Track(id, index, event) if id == self.job_id => {
                    self.receive_track(index, event);
                }
                Event::RipEnded(id, ending) if id == self.job_id => {
                    let job = self.job.take();
                    let skipped = matches!(job, Some(Job::Ripping { skipping: true, .. }));
                    self.receive_ending(ending, skipped);
                }
                Event::TagsSaved(id, problems) if id == self.job_id => {
                    self.job = None;
                    self.receive_saved(&problems);
                }
                // from a job that was replaced
                _ => {}
            }
        }
    }

    // ------------------------------------------
    // Questions
    // ------------------------------------------

    fn show_question(&mut self, ctx: &egui::Context) {
        let Some(question) = self.question.clone() else {
            return;
        };

        let (title, detail, buttons): (_, _, &[&str]) = match &question {
            Question::ReadDisc => (
                "Read the CD again?".to_string(),
                "Your changes to the names or the art are not in any file yet, and will be lost.",
                &["Keep them", "Read CD"],
            ),
            Question::Replace(files) => (
                format!("Replace {}?", count(*files, "file")),
                "The music folder already has files with these names.",
                &["Cancel", "Skip them", "Replace"],
            ),
            Question::CloseUnsaved => (
                "Close without saving?".to_string(),
                "Your changes to the names or the art are not in any file yet.",
                &["Keep editing", "Discard and close"],
            ),
            Question::CloseRipping => (
                "Stop ripping and close?".to_string(),
                "The tracks that are finished are kept.",
                &["Keep ripping", "Stop and close"],
            ),
        };

        let mut answer = None;

        let modal = egui::Modal::new(egui::Id::new("question")).show(ctx, |ui| {
            ui.heading(title);
            ui.add_space(5.0);
            ui.label(detail);
            ui.add_space(10.0);

            ui.horizontal(|ui| {
                for (index, text) in buttons.iter().enumerate() {
                    if ui.button(*text).clicked() {
                        answer = Some(index);
                    }
                }
            });
        });

        // Esc, or a click outside the question. the first button never loses anything
        if answer.is_none() && modal.should_close() {
            answer = Some(0);
        }
        let Some(answer) = answer else {
            return;
        };

        self.question = None;
        match (question, answer) {
            (_, 0) => {}
            (Question::ReadDisc, _) => self.read(ctx),
            (Question::Replace(_), answer) => self.rip(ctx, answer == 1),
            (Question::CloseUnsaved | Question::CloseRipping, _) => {
                self.closing = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
        ctx.request_repaint();
    }

    // the window for choosing between several releases
    fn show_chooser(&mut self, ctx: &egui::Context) {
        let Some(chooser) = &mut self.chooser else {
            return;
        };

        let window = ctx.screen_rect().size();
        let width = (window.x - 80.0).min(620.0 * FONT_SCALE);
        let height = (window.y - 200.0).min(420.0 * FONT_SCALE);

        // None while choosing
        let mut answer = None;

        let modal = egui::Modal::new(egui::Id::new("chooser")).show(ctx, |ui| {
            ui.set_width(width);

            ui.heading("Choose the album");
            ui.add_space(5.0);
            ui.label(if chooser.found.exact {
                "This CD was released more than once. The names are usually the same."
            } else {
                "MusicBrainz doesn't know this exact CD. These have the same number of tracks."
            });
            ui.add_space(10.0);

            egui::ScrollArea::vertical().max_height(height).auto_shrink([false, true]).show(
                ui,
                |ui| {
                    for (index, choice) in chooser.found.choices.iter().enumerate() {
                        let row = show_choice(ui, choice, index == chooser.selected);
                        if row.clicked() || row.double_clicked() {
                            chooser.selected = index;
                        }
                        if row.double_clicked() {
                            answer = Some(true);
                        }
                    }
                },
            );

            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if ui.button("Cancel").clicked() {
                    answer = Some(false);
                }
                if ui.button("Use this album").clicked() {
                    answer = Some(true);
                }
            });
        });

        if answer.is_none() && modal.should_close() {
            answer = Some(false);
        }
        let Some(use_it) = answer else {
            return;
        };

        if let Some(mut chooser) = self.chooser.take() {
            if use_it {
                self.use_release(ctx, chooser.found.choices.swap_remove(chooser.selected));
            } else {
                self.say("No album chosen. Type the artist and album and press Look up, or type all of the names yourself");
            }
        }
        ctx.request_repaint();
    }

    // ------------------------------------------
    // Window
    // ------------------------------------------

    fn show_buttons(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let idle = self.job.is_none();
        let loaded = self.disc.is_some();
        let ripped = self.disc.as_ref().is_some_and(LoadedDisc::has_files);

        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = TOP_BUTTON_SPACING;

            let mut button = |text: &str, enabled: bool| {
                ui.add_enabled_ui(enabled, |ui| {
                    ui.add_sized(TOP_BUTTON_SIZE, egui::Button::new(text))
                })
                .inner
            };

            let read = button("Read CD", idle).on_hover_text("List the tracks and find their names");
            let look_up = button("Look up", idle && loaded).on_hover_text(
                "Find the names and the album art on MusicBrainz. If you typed an artist or album, it searches for that",
            );
            // The button that started the rip stops it
            let rip = if self.is_ripping() {
                button("Stop", true)
            } else {
                button("Rip", idle && loaded).on_hover_text("Make files of the ticked tracks")
            };
            let save = button("Save tags", idle && ripped)
                .on_hover_text("Write the names and the art into the files that were made");

            if read.clicked() {
                self.request_read(&ctx);
            }
            if look_up.clicked() {
                self.look_up(&ctx);
            }
            if rip.clicked() {
                if let Some(Job::Ripping { stopper, .. }) = &self.job {
                    stopper.store(true, Ordering::Relaxed);
                } else {
                    self.request_rip(&ctx);
                }
            }
            if save.clicked() {
                self.save_tags(&ctx);
            }

            let status = match &self.job {
                None => return,
                Some(Job::Reading) => "Reading the CD".to_string(),
                Some(Job::LookingUp) => "Asking MusicBrainz".to_string(),
                Some(Job::Ripping { stopper, .. }) if stopper.load(Ordering::Relaxed) => {
                    "Stopping".to_string()
                }
                Some(Job::Ripping { .. }) => "Ripping".to_string(),
                Some(Job::SavingTags(_)) => "Saving the tags".to_string(),
            };

            ui.add_space(TOP_BUTTON_SPACING);
            ui.spinner();
            ui.add(egui::Label::new(status).truncate());
        });
    }

    fn show_settings(&mut self, ui: &mut egui::Ui, window: &eframe::Frame) {
        let ctx = ui.ctx().clone();

        ui.add_enabled_ui(!self.is_ripping(), |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().button_padding.y = 4.0;

                ui.label("Save as");
                for save_as in SaveAs::ALL {
                    ui.selectable_value(&mut self.save_as, save_as, save_as.name())
                        .on_hover_text(save_as.hint());
                }

                ui.add_space(12.0);
                ui.label("in");
                if ui.add_enabled(!self.picking, egui::Button::new("Change folder...")).clicked() {
                    self.pick_folder(&ctx, window);
                }
                ui.add(egui::Label::new(self.music.display().to_string()).truncate());
            });
        });
    }

    fn show_tracks(&mut self, ui: &mut egui::Ui) {
        let editable = self.job.is_none();
        let Some(disc) = &mut self.disc else {
            return;
        };

        let spacing = 8.0;
        let scroll_bar = ui.spacing().scroll.allocated_width();
        let fixed = TICK_WIDTH + NUMBER_WIDTH + LENGTH_WIDTH + STATUS_WIDTH;
        let rest = (ui.available_width() - fixed - 5.0 * spacing - scroll_bar).max(100.0);
        let title_width = rest * 0.6;
        let artist_width = rest - title_width;

        ui.spacing_mut().item_spacing = egui::vec2(spacing, ROW_SPACING);

        ui.horizontal(|ui| {
            let mut all = disc.rows.iter().all(|row| row.chosen);
            let some = disc.rows.iter().any(|row| row.chosen);
            cell(ui, TICK_WIDTH, |ui| {
                let mixed = some && !all;
                let tick = egui::Checkbox::without_text(&mut all).indeterminate(mixed);
                if ui.add_enabled(editable, tick).on_hover_text("Tick all tracks").changed() {
                    for row in &mut disc.rows {
                        row.chosen = all;
                    }
                }
            });
            for (width, name) in [
                (NUMBER_WIDTH, "#"),
                (title_width, "Title"),
                (artist_width, "Artist"),
                (LENGTH_WIDTH, "Length"),
                (STATUS_WIDTH, "Status"),
            ] {
                cell(ui, width, |ui| ui.strong(name));
            }
        });

        // The files that were made say who the artist is, even where the box is empty
        let album_artist = disc.album.artist.clone();
        let mut edited = false;

        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            for ((row, names), track) in
                disc.rows.iter_mut().zip(&mut disc.album.tracks).zip(&disc.contents.tracks)
            {
                ui.horizontal(|ui| {
                    cell(ui, TICK_WIDTH, |ui| {
                        ui.add_enabled(editable, egui::Checkbox::without_text(&mut row.chosen))
                    });
                    cell(ui, NUMBER_WIDTH, |ui| ui.label(names.number.to_string()));
                    edited |= show_field(ui, &mut names.title, "", title_width, editable);
                    edited |= show_field(ui, &mut names.artist, &album_artist, artist_width, editable);
                    cell(ui, LENGTH_WIDTH, |ui| ui.label(minutes(track.duration())));
                    cell(ui, STATUS_WIDTH, |ui| match &row.status {
                        Status::Waiting => ui.label(""),
                        Status::Ripping(part) => {
                            ui.add(egui::ProgressBar::new(*part).show_percentage())
                        }
                        Status::Done => ui.colored_label(DONE_COLOUR, "Done"),
                        Status::Failed(reason) => {
                            ui.colored_label(ERROR_COLOUR, "Failed").on_hover_text(reason)
                        }
                    });
                });
            }
        });

        disc.edited |= edited;
    }

    fn show_album(&mut self, ctx: &egui::Context, window: &eframe::Frame) {
        let editable = self.job.is_none();
        let can_pick = editable && !self.picking;
        let Some(disc) = &mut self.disc else {
            return;
        };

        let frame = egui::Frame::side_top_panel(&ctx.style())
            .inner_margin(egui::Margin::symmetric(CONTENT_PADDING, 10));
        let mut pick_art = false;

        egui::TopBottomPanel::bottom("album").frame(frame).show(ctx, |ui| {
            ui.horizontal_top(|ui| {
                pick_art = show_artwork(ui, disc.art.as_ref(), can_pick);
                ui.add_space(8.0);

                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(10.0, ROW_SPACING);
                    let width = ui.available_width() - LABEL_WIDTH - 10.0;
                    let album = &mut disc.album;

                    for (label, value, hint, names_album) in [
                        ("Album", &mut album.title, "", true),
                        ("Album artist", &mut album.artist, "", true),
                        ("Year", &mut album.year, "", false),
                        ("Genre", &mut album.genre, "", false),
                        ("Disc number", &mut album.disc, "Such as 1, or 1/2 for the first of two", false),
                    ] {
                        ui.horizontal(|ui| {
                            cell(ui, LABEL_WIDTH, |ui| ui.label(label));
                            if show_field(ui, value, hint, width, editable) {
                                disc.edited = true;
                                disc.typed_album |= names_album;
                            }
                        });
                    }
                });
            });
        });

        if pick_art {
            self.pick_art(ctx, window);
        }
    }
}

// a part of a row with a fixed width, so that the columns line up
fn cell<R>(ui: &mut egui::Ui, width: f32, content: impl FnOnce(&mut egui::Ui) -> R) -> R {
    ui.allocate_ui_with_layout(
        egui::vec2(width, TEXT_BOX_HEIGHT),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.set_min_width(width);
            ui.set_max_width(width);
            content(ui)
        },
    )
    .inner
}

// returns true if the text was changed
fn show_field(
    ui: &mut egui::Ui,
    value: &mut String,
    hint: &str,
    width: f32,
    editable: bool,
) -> bool {
    let field = egui::TextEdit::singleline(value)
        .hint_text(hint)
        .margin(TEXT_BOX_MARGIN)
        .interactive(editable);
    ui.add_sized([width, TEXT_BOX_HEIGHT], field).changed()
}

// one row in the list of releases to choose from
fn show_choice(ui: &mut egui::Ui, choice: &Choice, selected: bool) -> egui::Response {
    let frame = egui::Frame::new()
        .fill(if selected { SELECTED_ROW_COLOUR } else { egui::Color32::TRANSPARENT })
        .inner_margin(8);

    let row = frame.show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.spacing_mut().item_spacing.y = 2.0;
        // Clicking anywhere on the row selects it, so the text must not catch the click
        ui.style_mut().interaction.selectable_labels = false;

        ui.add(egui::Label::new(egui::RichText::new(&choice.title).strong()).truncate());
        ui.add(egui::Label::new(&choice.artist).truncate());
        ui.add(egui::Label::new(&choice.detail).truncate());
    });

    row.response.interact(egui::Sense::click())
}

// returns true if it was clicked
fn show_artwork(ui: &mut egui::Ui, art: Option<&Art>, can_pick: bool) -> bool {
    let sense = if can_pick { egui::Sense::click() } else { egui::Sense::hover() };
    let (rect, response) = ui.allocate_exact_size(egui::Vec2::splat(ARTWORK_SIZE), sense);

    ui.painter().rect_filled(rect, 2.0, ui.visuals().extreme_bg_color);
    match art {
        Some(art) => egui::Image::new(&art.texture).paint_at(ui, rect),
        None => {
            ui.painter().text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                "No album art",
                egui::TextStyle::Body.resolve(ui.style()),
                TEXT_COLOUR,
            );
        }
    }

    response.on_hover_text("Click to choose an image, or drop one on the window").clicked()
}

impl eframe::App for MyApp {
    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        // a path that isn't Unicode can't be stored
        if let Some(folder) = self.music.to_str() {
            storage.set_string(MUSIC_KEY, folder.to_string());
        }
        storage.set_string(FORMAT_KEY, self.save_as.name().to_string());
    }

    // only the settings above are kept
    fn persist_egui_memory(&self) -> bool {
        false
    }

    // don't leave half a file behind
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        match self.job.take() {
            Some(Job::Ripping { stopper, thread, .. }) => {
                stopper.store(true, Ordering::Relaxed);
                let _ = thread.join();
            }
            Some(Job::SavingTags(thread)) => {
                let _ = thread.join();
            }
            _ => {}
        }
    }

    fn update(&mut self, ctx: &egui::Context, window: &mut eframe::Frame) {
        self.receive_events(ctx);

        if ctx.input(|i| i.viewport().close_requested()) && !self.closing {
            let question = if self.is_ripping() {
                Some(Question::CloseRipping)
            } else if self.has_unsaved_edits() {
                Some(Question::CloseUnsaved)
            } else {
                None
            };
            if question.is_some() {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.question = question;
            }
        }

        let dropped = ctx.input(|i| i.raw.dropped_files.clone());
        if let Some(path) = dropped.into_iter().find_map(|file| file.path) {
            self.load_art(ctx, path);
        }

        self.show_question(ctx);
        // Only one of them is shown at a time
        if self.question.is_none() {
            self.show_chooser(ctx);
        }

        self.show_album(ctx, window);

        let hovering = ctx.input(|i| !i.raw.hovered_files.is_empty());
        let (fill, border_width, border_colour) = if hovering {
            (DROP_BACKGROUND_COLOUR, BORDER_WIDTH_LARGE, egui::Color32::LIGHT_BLUE)
        } else {
            (BACKGROUND_COLOUR, BORDER_WIDTH_NORMAL, egui::Color32::DARK_GRAY)
        };
        let frame = egui::Frame::new()
            .fill(fill)
            .stroke(egui::Stroke::new(border_width, border_colour))
            // The content must not move when the border gets thicker
            .inner_margin(f32::from(CONTENT_PADDING) - border_width);

        egui::CentralPanel::default().frame(frame).show(ctx, |ui| {
            ui.vertical_centered(|ui| {
                if hovering {
                    ui.label("Release to use this image as the album art");
                } else if self.message_is_error {
                    ui.colored_label(ERROR_COLOUR, &self.message);
                } else {
                    ui.label(&self.message);
                }
            });

            ui.add_space(12.0);
            self.show_buttons(ui);
            ui.add_space(8.0);
            self.show_settings(ui, window);
            ui.add_space(12.0);

            if self.disc.is_some() {
                self.show_tracks(ui);
                return;
            }

            ui.add_space(100.0);
            ui.vertical_centered(|ui| {
                ui.label(egui::RichText::new("♫").size(80.0).color(NOTE_COLOUR));
                ui.add_space(15.0);
                ui.heading("Put In an Audio CD");
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rip::tests::{TestDisc, album, art};
    use std::time::Instant;

    // an app that has read this disc, and got its names
    fn open(disc: &TestDisc, ctx: &egui::Context) -> MyApp {
        let contents = disc::Disc::open(&disc.source()).unwrap().contents().unwrap();
        let mut app = MyApp { music: disc.music(), ..Default::default() };
        app.disc = Some(LoadedDisc::new(disc.source(), contents));
        app.receive_names(ctx, Ok(Box::new(Names { album: album(), art: Ok(Some(art(50))) })));
        app
    }

    fn wait(app: &mut MyApp, ctx: &egui::Context, done: impl Fn(&MyApp) -> bool) {
        let started = Instant::now();
        while !done(app) {
            assert!(started.elapsed() < Duration::from_secs(30), "{}", app.message);
            std::thread::sleep(Duration::from_millis(5));
            app.receive_events(ctx);
        }
    }

    fn idle(app: &MyApp) -> bool {
        app.job.is_none()
    }

    fn loaded(app: &mut MyApp) -> &mut LoadedDisc {
        app.disc.as_mut().unwrap()
    }

    #[test]
    fn a_dropped_image_is_kept_through_a_lookup_and_saved() {
        let disc = TestDisc::new("app-art", "");
        let ctx = egui::Context::default();
        let mut app = open(&disc, &ctx);
        app.request_rip(&ctx);
        wait(&mut app, &ctx, idle);
        assert!(app.message.starts_with("Finished. 3 tracks"), "{}", app.message);
        assert!(!app.has_unsaved_edits());

        let image = disc.0.join("cover.jpg");
        std::fs::write(&image, art(200)).unwrap();
        app.load_art(&ctx, image);
        wait(&mut app, &ctx, MyApp::has_unsaved_edits);
        let own = loaded(&mut app).art.as_ref().unwrap().jpeg.clone();
        app.receive_names(&ctx, Ok(Box::new(Names { album: album(), art: Ok(Some(art(50))) })));
        assert_eq!(loaded(&mut app).art.as_ref().unwrap().jpeg, own);

        app.save_tags(&ctx);
        wait(&mut app, &ctx, idle);
        assert!(!app.has_unsaved_edits());
        let (_, path) = loaded(&mut app).rows[0].files[0].clone();
        let tag = id3::Tag::read_from_path(path).unwrap();
        assert_eq!(tag.pictures().next().unwrap().data, own);
    }

    #[test]
    fn a_retry_only_does_the_tracks_that_failed() {
        let disc = TestDisc::new("app-retry", "bad 500\n");
        let ctx = egui::Context::default();
        let mut app = open(&disc, &ctx);

        app.request_rip(&ctx);
        wait(&mut app, &ctx, idle);
        assert!(app.message.contains("Could not read track 2."), "{}", app.message);
        let chosen: Vec<_> = loaded(&mut app).rows.iter().map(|row| row.chosen).collect();
        assert_eq!(chosen, [false, true, false]);

        // the disc was cleaned
        std::fs::write(disc.0.join("disc.txt"), "0\n451\n760\n910\n").unwrap();
        app.request_rip(&ctx);
        assert_eq!(app.question, None);
        wait(&mut app, &ctx, idle);
        assert!(app.message.starts_with("Finished. 3 tracks"), "{}", app.message);
    }

    #[test]
    fn existing_files_are_only_replaced_after_a_yes() {
        let disc = TestDisc::new("app-replace", "");
        let ctx = egui::Context::default();
        let mut app = open(&disc, &ctx);
        let path = album().path(&disc.music(), &album().tracks[0], Format::Mp3);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "mine").unwrap();

        app.request_rip(&ctx);
        assert_eq!(app.question, Some(Question::Replace(1)));
        assert!(idle(&app));
        assert_eq!(std::fs::read(&path).unwrap(), b"mine");
    }

    #[test]
    fn edits_are_not_lost_without_a_question() {
        let disc = TestDisc::new("app-edits", "");
        let ctx = egui::Context::default();
        let mut app = open(&disc, &ctx);
        loaded(&mut app).edited = true;

        app.request_read(&ctx);
        assert_eq!(app.question, Some(Question::ReadDisc));
        assert!(idle(&app));
    }

    #[test]
    fn several_releases_or_a_doubtful_one_open_the_chooser() {
        let disc = TestDisc::new("app-chooser", "");
        let ctx = egui::Context::default();
        let choice = Choice {
            id: "r".to_string(),
            group: None,
            title: "Album".to_string(),
            artist: "Artist".to_string(),
            detail: String::new(),
            album: Some(album()),
        };

        for (choices, exact) in [(vec![choice.clone()], false), (vec![choice.clone(), choice], true)]
        {
            let mut app = open(&disc, &ctx);
            app.receive_releases(&ctx, Ok(Found { choices, exact }));
            assert!(app.chooser.is_some());
            assert!(idle(&app));
        }
    }
}
