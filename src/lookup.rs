/// finds the names of an album on MusicBrainz, and its cover in the Cover Art Archive. both are free
/// online libraries made by volunteers.
///
/// https://musicbrainz.org/doc/MusicBrainz_API
/// https://musicbrainz.org/doc/Cover_Art_Archive/API
///
/// only the positions of the tracks on the disc are sent, or the artist and album that you typed.
use crate::disc::{Contents, SECTORS_PER_SECOND};
use crate::tags::{Album, TrackNames};

use serde::Deserialize;
use serde::de::DeserializeOwned;
use ureq::Agent;
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};

use std::fmt;
use std::sync::Mutex;
use std::time::{Duration, Instant};

// MusicBrainz asks apps to say who they are, and for a way to reach the maker. it can refuse apps that
// don't. to add yours, end this with " ( your web site or email )"
const USER_AGENT: &str = concat!("cd-ripper/", env!("CARGO_PKG_VERSION"));

const TIMEOUT: Duration = Duration::from_secs(30);

// MusicBrainz blocks computers that ask more than once a second
const TIME_BETWEEN: Duration = Duration::from_millis(1100);
const TRIES: u32 = 3;

const MAX_COVER_BYTES: u64 = 30 * 1024 * 1024;

// everything that is shown about a release
const DETAILS: &str = "recordings artist-credits release-groups genres";
// a lookup by disc always has the disc ids, and is refused if it asks for them
const DETAILS_AND_DISCS: &str = "recordings artist-credits release-groups genres discids";

const VARIOUS_ARTISTS: &str = "Various Artists";

#[derive(Debug)]
pub enum LookupError {
    NotFound,
    OtherTracks,
    Failed(ureq::Error),
}

impl fmt::Display for LookupError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::NotFound => write!(f, "MusicBrainz doesn't have this album"),
            Self::OtherTracks => {
                write!(f, "No disc of that release has the same number of tracks as this CD")
            }
            Self::Failed(ureq::Error::StatusCode(code)) => {
                write!(f, "MusicBrainz could not answer. Try again later (error {code})")
            }
            Self::Failed(error) => write!(f, "Could not reach MusicBrainz: {error}"),
        }
    }
}

/// One release of an album to choose from. The same album is often released many times.
#[derive(Clone, Debug, PartialEq)]
pub struct Choice {
    pub id: String,
    pub group: Option<String>,
    pub title: String,
    pub artist: String,
    /// Such as "1994, GB, 2 CD".
    pub detail: String,
    /// None until `details` asks for it.
    pub album: Option<Album>,
}

#[derive(Debug)]
pub struct Found {
    /// There is always at least one.
    pub choices: Vec<Choice>,
    /// False if the disc itself was not recognised, only something like it.
    pub exact: bool,
}

pub struct Lookup {
    agent: Agent,
    musicbrainz: String,
    covers: String,
}

// ------------------------------------------
// The answers of MusicBrainz, as far as we use them
// ------------------------------------------

#[derive(Deserialize)]
struct Releases {
    #[serde(default)]
    releases: Vec<Release>,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct Release {
    id: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    disambiguation: Option<String>,
    #[serde(default)]
    artist_credit: Vec<Credit>,
    #[serde(default)]
    date: Option<String>,
    #[serde(default)]
    country: Option<String>,
    #[serde(default)]
    release_group: Option<Group>,
    #[serde(default)]
    genres: Vec<Genre>,
    #[serde(default)]
    media: Vec<Medium>,
}

#[derive(Deserialize)]
struct Credit {
    name: String,
    // the text up to the next name, such as " & "
    #[serde(default)]
    joinphrase: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct Group {
    id: String,
    #[serde(default)]
    first_release_date: Option<String>,
    #[serde(default)]
    genres: Vec<Genre>,
}

#[derive(Deserialize)]
struct Genre {
    name: String,
    #[serde(default)]
    count: i32,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct Medium {
    #[serde(default)]
    position: Option<u32>,
    #[serde(default)]
    format: Option<String>,
    #[serde(default)]
    track_count: usize,
    #[serde(default)]
    discs: Vec<DiscId>,
    #[serde(default)]
    tracks: Vec<Track>,
}

#[derive(Deserialize)]
struct DiscId {
    id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct Track {
    #[serde(default)]
    title: String,
    // in milliseconds
    #[serde(default)]
    length: Option<u64>,
    #[serde(default)]
    artist_credit: Vec<Credit>,
}

impl Lookup {
    pub fn new() -> Self {
        let musicbrainz = "https://musicbrainz.org".to_string();
        let covers = "https://coverartarchive.org".to_string();

        // a pretend server, to go with a pretend disc
        #[cfg(debug_assertions)]
        if let Ok(server) = std::env::var("CD_RIPPER_TEST_SERVER") {
            return Self::with_servers(server.clone(), server);
        }

        Self::with_servers(musicbrainz, covers)
    }

    fn with_servers(musicbrainz: String, covers: String) -> Self {
        let agent = Agent::config_builder()
            .timeout_global(Some(TIMEOUT))
            .user_agent(USER_AGENT)
            .tls_config(
                TlsConfig::builder()
                    .provider(TlsProvider::NativeTls)
                    .root_certs(RootCerts::PlatformVerifier)
                    .build(),
            )
            .build()
            .into();

        Self { agent, musicbrainz, covers }
    }

    /// Finds the releases of the disc in the drive.
    pub fn by_disc(&self, contents: &Contents) -> Result<Found, LookupError> {
        // the answer has discs with nearly the same positions if the id is not known
        let answer: Releases = self.ask(
            &format!("discid/{}", contents.id),
            &[("toc", &contents.positions), ("cdstubs", "no"), ("inc", DETAILS)],
        )?;

        let exact = answer
            .releases
            .iter()
            .flat_map(|release| &release.media)
            .flat_map(|medium| &medium.discs)
            .any(|disc| disc.id == contents.id);

        let choices: Vec<Choice> = answer
            .releases
            .iter()
            .filter_map(|release| {
                let album = release.album(contents)?;
                Some(Choice { album: Some(album), ..release.choice() })
            })
            .collect();

        if choices.is_empty() { Err(LookupError::NotFound) } else { Ok(Found { choices, exact }) }
    }

    /// Finds releases by name. Either name can be empty, but not both.
    pub fn by_name(
        &self,
        artist: &str,
        album: &str,
        contents: &Contents,
    ) -> Result<Found, LookupError> {
        let mut terms = Vec::new();
        for (field, name) in [("artist", artist.trim()), ("release", album.trim())] {
            if !name.is_empty() {
                // inside quotes only these two have a meaning
                let name = name.replace('\\', "\\\\").replace('"', "\\\"");
                terms.push(format!("{field}:\"{name}\""));
            }
        }
        let query = terms.join(" AND ");
        let answer: Releases = self.ask("release", &[("query", &query), ("limit", "50")])?;

        // these can be this disc. the search has the best match first, and that order is kept
        let tracks = contents.tracks.len();
        let choices: Vec<Choice> = answer
            .releases
            .iter()
            .filter(|release| release.media.iter().any(|medium| medium.track_count == tracks))
            .map(Release::choice)
            .collect();

        match (answer.releases.is_empty(), choices.is_empty()) {
            (true, _) => Err(LookupError::NotFound),
            (false, true) => Err(LookupError::OtherTracks),
            _ => Ok(Found { choices, exact: false }),
        }
    }

    /// The names of the tracks of a release.
    pub fn album(&self, choice: &Choice, contents: &Contents) -> Result<Album, LookupError> {
        if let Some(album) = &choice.album {
            return Ok(album.clone());
        }

        let release: Release =
            self.ask(&format!("release/{}", choice.id), &[("inc", DETAILS_AND_DISCS)])?;
        release.album(contents).ok_or(LookupError::OtherTracks)
    }

    /// The front cover, as it was uploaded. None if there isn't one.
    pub fn cover(&self, choice: &Choice) -> Result<Option<Vec<u8>>, ureq::Error> {
        let mut places = vec![format!("release/{}", choice.id)];
        // the cover of another release of the same album
        places.extend(choice.group.iter().map(|group| format!("release-group/{group}")));

        for place in places {
            // the archive didn't make the large size for every old image
            for size in [1200, 500] {
                let url = format!("{}/{place}/front-{size}", self.covers);
                match self.agent.get(url).call() {
                    Ok(mut answer) => {
                        let body = answer.body_mut().with_config().limit(MAX_COVER_BYTES);
                        return body.read_to_vec().map(Some);
                    }
                    Err(ureq::Error::StatusCode(404)) => {}
                    Err(error) => return Err(error),
                }
            }
        }

        Ok(None)
    }

    fn ask<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, &str)],
    ) -> Result<T, LookupError> {
        let mut tries = 0;

        loop {
            wait_for_turn();
            tries += 1;

            let answer = self
                .agent
                .get(format!("{}/ws/2/{path}", self.musicbrainz))
                .query("fmt", "json")
                .query_pairs(query.iter().copied())
                .call();

            match answer {
                Ok(mut answer) => {
                    return answer.body_mut().read_json().map_err(LookupError::Failed);
                }
                Err(ureq::Error::StatusCode(404)) => return Err(LookupError::NotFound),
                // it is busy, or the connection broke
                Err(ureq::Error::StatusCode(503) | ureq::Error::Io(_)) if tries < TRIES => {}
                Err(error) => return Err(LookupError::Failed(error)),
            }
        }
    }
}

fn wait_for_turn() {
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);

    let mut last = LAST.lock().unwrap_or_else(|error| error.into_inner());
    if let Some(last) = *last {
        std::thread::sleep(TIME_BETWEEN.saturating_sub(last.elapsed()));
    }
    *last = Some(Instant::now());
}

impl Release {
    fn choice(&self) -> Choice {
        let formats: Vec<&str> =
            self.media.iter().map(|medium| medium.format.as_deref().unwrap_or("disc")).collect();
        let formats = match formats.as_slice() {
            [] => String::new(),
            [only] => only.to_string(),
            [first, rest @ ..] if rest.iter().all(|format| format == first) => {
                format!("{} {first}", formats.len())
            }
            _ => formats.join(" + "),
        };

        let detail: Vec<&str> = [
            self.date.as_deref(),
            self.country.as_deref(),
            Some(formats.as_str()),
            self.disambiguation.as_deref(),
        ]
        .into_iter()
        .flatten()
        .filter(|text| !text.is_empty())
        .collect();

        Choice {
            id: self.id.clone(),
            group: self.release_group.as_ref().map(|group| group.id.clone()),
            title: self.title.clone(),
            artist: names(&self.artist_credit),
            detail: detail.join(", "),
            album: None,
        }
    }

    // None if no disc of the release can be the one in the drive
    fn album(&self, contents: &Contents) -> Option<Album> {
        let medium = self
            .media
            .iter()
            .filter(|medium| medium.tracks.len() == contents.tracks.len())
            .min_by_key(|medium| {
                let known = medium.discs.iter().any(|disc| disc.id == contents.id);
                (!known, medium.difference(contents))
            })?;

        let position = medium.position.unwrap_or(1);
        let disc = if self.media.len() > 1 {
            format!("{position}/{}", self.media.len())
        } else {
            position.to_string()
        };

        // the year in which the album first came out, not that of a later release
        let group = self.release_group.as_ref();
        let date = group
            .and_then(|group| group.first_release_date.as_deref())
            .filter(|date| !date.is_empty())
            .or(self.date.as_deref())
            .unwrap_or_default();

        // far more people vote on the genre of an album than on that of one release
        let genre = [group.map(|group| &group.genres), Some(&self.genres)]
            .into_iter()
            .flatten()
            // the first one with the most votes
            .find_map(|genres| genres.iter().rev().max_by_key(|genre| genre.count))
            .map(|genre| capitals(&genre.name))
            .unwrap_or_default();

        let artist = names(&self.artist_credit);
        let tracks = medium
            .tracks
            .iter()
            .zip(&contents.tracks)
            .map(|(track, disc_track)| {
                let track_artist = names(&track.artist_credit);
                TrackNames {
                    number: disc_track.number,
                    title: track.title.clone(),
                    artist: if track_artist == artist { String::new() } else { track_artist },
                }
            })
            .collect();

        Some(Album {
            title: self.title.clone(),
            artist: if artist.is_empty() { VARIOUS_ARTISTS.to_string() } else { artist },
            year: date.chars().take(4).collect(),
            genre,
            disc,
            tracks,
        })
    }
}

impl Medium {
    // how much the lengths of the tracks differ from the disc, in milliseconds
    fn difference(&self, contents: &Contents) -> u64 {
        self.tracks
            .iter()
            .zip(&contents.tracks)
            .filter_map(|(track, disc_track)| {
                let length = u64::from(disc_track.sectors) * 1000 / u64::from(SECTORS_PER_SECOND);
                Some(track.length?.abs_diff(length))
            })
            .sum()
    }
}

fn names(credits: &[Credit]) -> String {
    credits
        .iter()
        .flat_map(|credit| [credit.name.as_str(), credit.joinphrase.as_deref().unwrap_or_default()])
        .collect()
}

// MusicBrainz writes genres in small letters
fn capitals(genre: &str) -> String {
    let mut result = String::new();
    let mut start = true;
    for c in genre.chars() {
        if start {
            result.extend(c.to_uppercase());
        } else {
            result.push(c);
        }
        start = matches!(c, ' ' | '-' | '/');
    }
    result
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::disc::DiscTrack;

    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::Arc;

    /// A pretend MusicBrainz. It answers the first page whose name is in the address, and remembers
    /// what was asked.
    pub fn server(pages: Vec<(&'static str, u16, Vec<u8>)>) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let asked = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&asked);

        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
                let request = lines.next().unwrap().unwrap();
                lines.take_while(|line| line.as_ref().is_ok_and(|line| !line.is_empty())).count();

                let page = pages.iter().find(|(name, _, _)| request.contains(name));
                let (code, body) = page.map_or((404, [].as_slice()), |(_, code, body)| (*code, body));
                log.lock().unwrap().push(request);
                let _ = write!(
                    stream,
                    "HTTP/1.1 {code} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(body);
            }
        });

        (address, asked)
    }

    fn contents(sectors: &[u32]) -> Contents {
        let track = |(index, sectors): (usize, &u32)| DiscTrack {
            number: index as u8 + 1,
            start: 0,
            sectors: *sectors,
        };
        Contents {
            tracks: sectors.iter().enumerate().map(track).collect(),
            id: "this-disc-".to_string(),
            positions: "1 2 900 150 500".to_string(),
        }
    }

    // two discs with two tracks each. the second one is in the drive
    const RELEASE: &str = r#"{
        "id": "r1", "title": "Set", "date": "2009-05-01", "country": "GB", "disambiguation": "",
        "artist-credit": [{"name": "Ann", "joinphrase": " & "}, {"name": "Bob", "joinphrase": ""}],
        "genres": [],
        "release-group": {"id": "g1", "first-release-date": "1994-02-03",
            "genres": [{"name": "pop", "count": 1}, {"name": "hip hop", "count": 4}]},
        "media": [
            {"position": 1, "format": "CD", "track-count": 2, "discs": [{"id": "other"}], "tracks": [
                {"title": "A", "length": 4000}, {"title": "B", "length": 5000}]},
            {"position": 2, "format": "CD", "track-count": 2, "discs": [{"id": "this-disc-"}], "tracks": [
                {"title": "C", "length": 60000, "artist-credit":
                    [{"name": "Ann", "joinphrase": " & "}, {"name": "Bob", "joinphrase": ""}]},
                {"title": "D", "length": null, "artist-credit": [{"name": "Cat"}]}]}
        ]}"#;

    #[test]
    fn a_known_disc_fills_in_everything() {
        let answer = format!(r#"{{"id": "this-disc-", "releases": [{RELEASE}]}}"#);
        let (address, asked) = server(vec![("/discid/this-disc-", 200, answer.into_bytes())]);
        let lookup = Lookup::with_servers(address.clone(), address);

        let found = lookup.by_disc(&contents(&[300, 375])).unwrap();
        assert!(found.exact);
        let [choice] = found.choices.as_slice() else { panic!() };
        assert_eq!(choice.artist, "Ann & Bob");
        assert_eq!(choice.detail, "2009-05-01, GB, 2 CD");

        let album = choice.album.as_ref().unwrap();
        assert_eq!((album.title.as_str(), album.artist.as_str()), ("Set", "Ann & Bob"));
        assert_eq!((album.year.as_str(), album.genre.as_str()), ("1994", "Hip Hop"));
        assert_eq!(album.disc, "2/2");
        let tracks: Vec<_> =
            album.tracks.iter().map(|track| (track.title.as_str(), track.artist.as_str())).collect();
        assert_eq!(tracks, [("C", ""), ("D", "Cat")]);

        let request = &asked.lock().unwrap()[0];
        // the real server refuses this one
        assert!(!request.contains("discids"), "{request}");
        assert!(request.contains("cdstubs=no") && request.contains("toc=1"), "{request}");
    }

    #[test]
    fn an_unknown_disc_goes_by_the_lengths_of_the_tracks() {
        let release: Release = serde_json::from_str(RELEASE).unwrap();
        let mut contents = contents(&[300, 375]);
        contents.id = "unknown".to_string();

        assert_eq!(release.album(&contents).unwrap().disc, "1/2");
        contents.tracks.pop();
        assert!(release.album(&contents).is_none());
    }

    #[test]
    fn a_search_only_offers_releases_with_as_many_tracks() {
        let answer = br#"{"releases": [
            {"id": "r2", "title": "Long", "media": [{"format": "CD", "track-count": 9}]},
            {"id": "r1", "title": "Set", "media": [{"format": "CD", "track-count": 2}]}]}"#;
        let (address, asked) = server(vec![
            ("/release/r1", 200, RELEASE.as_bytes().to_vec()),
            ("/release?", 200, answer.to_vec()),
        ]);
        let lookup = Lookup::with_servers(address.clone(), address);
        let contents = contents(&[300, 375]);

        let found = lookup.by_name("Ann \"A\"", "", &contents).unwrap();
        assert!(!found.exact);
        assert_eq!(found.choices.len(), 1);
        assert_eq!(lookup.album(&found.choices[0], &contents).unwrap().title, "Set");

        let request = asked.lock().unwrap()[0].clone();
        assert!(request.contains("query=artist%3A%22Ann%20%5C%22A%5C%22%22"), "{request}");
    }

    #[test]
    fn covers_fall_back_to_the_small_size_and_then_the_album() {
        let choice = Choice {
            id: "r1".to_string(),
            group: Some("g1".to_string()),
            title: String::new(),
            artist: String::new(),
            detail: String::new(),
            album: None,
        };

        let (address, _) = server(vec![("/release-group/g1/front-500", 200, b"cover".to_vec())]);
        let lookup = Lookup::with_servers(address.clone(), address);
        assert_eq!(lookup.cover(&choice).unwrap().unwrap(), b"cover");

        let (address, _) = server(vec![]);
        let lookup = Lookup::with_servers(address.clone(), address);
        assert_eq!(lookup.cover(&choice).unwrap(), None);
    }

    #[test]
    fn problems_are_told_apart() {
        let (address, asked) = server(vec![("/release?", 503, vec![])]);
        let lookup = Lookup::with_servers(address.clone(), address);
        let contents = contents(&[300]);

        assert!(matches!(lookup.by_disc(&contents), Err(LookupError::NotFound)));
        let busy = lookup.by_name("Ann", "", &contents);
        assert!(matches!(busy, Err(LookupError::Failed(ureq::Error::StatusCode(503)))));
        assert_eq!(asked.lock().unwrap().len(), 1 + TRIES as usize);
    }

    // asks the real servers, so it only runs with: cargo test -- --ignored
    #[test]
    #[ignore]
    fn the_real_servers_know_a_real_disc() {
        // the example of https://musicbrainz.org/doc/Disc_ID_Calculation
        let starts = [0, 15213, 32164, 46442, 63264, 80339];
        let mut contents = Contents::new(&crate::disc::image::toc(&starts, 95312, 6)).unwrap();
        let lookup = Lookup::new();

        let found = lookup.by_disc(&contents).unwrap();
        assert!(found.exact);
        let choice = &found.choices[0];
        assert_eq!(choice.artist, "Ettella Diamant");
        assert_eq!(lookup.album(choice, &contents).unwrap().tracks.len(), 6);

        // the same positions without the id
        contents.id = "-".to_string();
        let similar = lookup.by_disc(&contents).unwrap();
        assert!(!similar.exact);

        let named = lookup.by_name("Ettella Diamant", "Ettella Diamant", &contents).unwrap();
        let album = lookup.album(&named.choices[0], &contents).unwrap();
        assert_eq!(album.artist, "Ettella Diamant");
    }

    #[test]
    #[ignore]
    fn the_real_archive_has_a_cover() {
        let choice = Choice {
            id: "d3dc4be9-9749-4959-99e5-133d0cb467fe".to_string(),
            group: None,
            title: String::new(),
            artist: String::new(),
            detail: String::new(),
            album: None,
        };
        let cover = Lookup::new().cover(&choice).unwrap().unwrap();
        assert!(crate::artwork::prepare(&cover).is_ok());
    }
}
