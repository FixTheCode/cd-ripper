/// turns the sound of a CD into MP3 or FLAC. the sound arrives in small parts, so that a long track
/// doesn't fill the memory.
use flacenc::bitsink::ByteSink;
use flacenc::component::{BitRepr, StreamInfo};
use flacenc::config;
use flacenc::error::{Verified, Verify};
use flacenc::source::{Context, Fill, FrameBuf};
use mp3lame_encoder::{Bitrate, BuildError, Builder, Encoder, FlushGap, InterleavedPcm, Mode, Quality};

use std::error::Error;
use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::Path;

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

const SAMPLE_RATE: u32 = 44_100;
const CHANNELS: usize = 2;
const BYTES_PER_SAMPLE: usize = 2;

// room for what LAME still holds at the end of a track. its documentation asks for 7200
const FLUSH_BYTES: usize = 16 * 1024;

// samples in one FLAC block. a multiple of the 588 in a sector, so the last block is never too short
const FLAC_BLOCK: usize = 588 * 7;
const FLAC_BLOCK_BYTES: usize = FLAC_BLOCK * CHANNELS * BYTES_PER_SAMPLE;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Format {
    Mp3,
    Flac,
}

impl Format {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Mp3 => "mp3",
            Self::Flac => "flac",
        }
    }

    pub fn start(self, path: &Path) -> Result<Box<dyn Encode>> {
        Ok(match self {
            Self::Mp3 => Box::new(Mp3::start(path)?),
            Self::Flac => Box::new(Flac::start(path)?),
        })
    }
}

pub trait Encode {
    /// Adds 16-bit little-endian stereo.
    fn write(&mut self, sound: &[u8]) -> Result<()>;
    fn finish(self: Box<Self>) -> Result<()>;
}

// ------------------------------------------
// MP3
// ------------------------------------------

struct Mp3 {
    file: BufWriter<File>,
    encoder: Encoder,
}

impl Mp3 {
    fn start(path: &Path) -> Result<Self> {
        let encoder = Builder::new().ok_or("could not start the MP3 encoder")?;
        let encoder = Self::set_up(encoder).map_err(|error| error.to_string())?;

        Ok(Self { file: BufWriter::new(File::create(path)?), encoder })
    }

    fn set_up(encoder: Builder) -> std::result::Result<Encoder, BuildError> {
        encoder
            .with_num_channels(CHANNELS as u8)?
            .with_sample_rate(SAMPLE_RATE)?
            .with_brate(Bitrate::Kbps320)?
            .with_mode(Mode::JointStereo)?
            // the authors of LAME recommend this one. "best" is much slower
            .with_quality(Quality::NearBest)?
            // tells players the exact length
            .with_to_write_vbr_tag(true)?
            .build()
    }
}

impl Encode for Mp3 {
    fn write(&mut self, sound: &[u8]) -> Result<()> {
        let samples: Vec<i16> = sound
            .chunks_exact(BYTES_PER_SAMPLE)
            .map(|bytes| i16::from_le_bytes([bytes[0], bytes[1]]))
            .collect();

        let size = mp3lame_encoder::max_required_buffer_size(samples.len() / CHANNELS);
        let mut mp3 = Vec::with_capacity(size);
        self.encoder.encode_to_vec(InterleavedPcm(&samples), &mut mp3).map_err(|error| error.to_string())?;
        Ok(self.file.write_all(&mp3)?)
    }

    fn finish(mut self: Box<Self>) -> Result<()> {
        // FlushNoGap would lose the last 0.03 seconds. it is for one encoder that makes many tracks
        let mut mp3 = Vec::with_capacity(FLUSH_BYTES);
        self.encoder.flush_to_vec::<FlushGap>(&mut mp3).map_err(|error| error.to_string())?;
        self.file.write_all(&mp3)?;

        // LAME left an empty frame at the start for the length, which is only known now
        let mut length = Vec::with_capacity(self.encoder.lame_tag_size());
        if self.encoder.lame_tag_encode_to_vec(&mut length).is_some() {
            self.file.seek(SeekFrom::Start(0))?;
            self.file.write_all(&length)?;
        }

        Ok(self.file.into_inner()?.sync_all()?)
    }
}

// ------------------------------------------
// FLAC
// ------------------------------------------

struct Flac {
    file: BufWriter<File>,
    config: Verified<config::Encoder>,
    info: StreamInfo,
    // counts the blocks, and makes the checksum of the sound
    context: Context,
    // sound that doesn't fill a block yet
    waiting: Vec<u8>,
    blocks: usize,
}

impl Flac {
    fn start(path: &Path) -> Result<Self> {
        let config = config::Encoder::default()
            .into_verified()
            .map_err(|(_, error)| error.to_string())?;
        let info = StreamInfo::new(SAMPLE_RATE as usize, CHANNELS, 8 * BYTES_PER_SAMPLE)
            .map_err(|error| error.to_string())?;

        let mut file = BufWriter::new(File::create(path)?);
        // a placeholder. the length and checksum are only known at the end
        write_flac_header(&mut file, &info)?;

        Ok(Self {
            file,
            config,
            info,
            context: Context::new(8 * BYTES_PER_SAMPLE, CHANNELS),
            waiting: Vec::new(),
            blocks: 0,
        })
    }

    fn write_block(&mut self, sound: &[u8]) -> Result<()> {
        let samples = sound.len() / (CHANNELS * BYTES_PER_SAMPLE);
        let mut buffer =
            FrameBuf::with_size(CHANNELS, samples).map_err(|error| error.to_string())?;
        buffer.fill_le_bytes(sound, BYTES_PER_SAMPLE).map_err(|error| error.to_string())?;
        self.context.fill_le_bytes(sound, BYTES_PER_SAMPLE).map_err(|error| error.to_string())?;

        let frame =
            flacenc::encode_fixed_size_frame(&self.config, &buffer, self.blocks, &self.info)
                .map_err(|error| error.to_string())?;
        self.info.update_frame_info(&frame);
        self.blocks += 1;

        let mut bytes = ByteSink::new();
        frame.write(&mut bytes).map_err(|error| error.to_string())?;
        Ok(self.file.write_all(bytes.as_slice())?)
    }
}

impl Encode for Flac {
    fn write(&mut self, sound: &[u8]) -> Result<()> {
        self.waiting.extend_from_slice(sound);

        let whole = self.waiting.len() / FLAC_BLOCK_BYTES * FLAC_BLOCK_BYTES;
        let rest = self.waiting.split_off(whole);
        let blocks = std::mem::replace(&mut self.waiting, rest);
        for block in blocks.chunks_exact(FLAC_BLOCK_BYTES) {
            self.write_block(block)?;
        }
        Ok(())
    }

    fn finish(mut self: Box<Self>) -> Result<()> {
        let rest = std::mem::take(&mut self.waiting);
        if !rest.is_empty() {
            self.write_block(&rest)?;
        }

        // the shorter last block doesn't count
        self.info
            .set_block_sizes(FLAC_BLOCK, FLAC_BLOCK)
            .map_err(|error| error.to_string())?;
        self.info.set_total_samples(self.context.total_samples());
        self.info.set_md5_digest(&self.context.md5_digest());

        self.file.seek(SeekFrom::Start(0))?;
        write_flac_header(&mut self.file, &self.info)?;
        Ok(self.file.into_inner()?.sync_all()?)
    }
}

fn write_flac_header(file: &mut impl Write, info: &StreamInfo) -> Result<()> {
    let mut bytes = ByteSink::new();
    info.write(&mut bytes).map_err(|error| error.to_string())?;
    let bytes = bytes.as_slice();

    file.write_all(b"fLaC")?;
    // the last (0x80) block of details, of type 0, and its length
    file.write_all(&[0x80, 0, 0, bytes.len() as u8])?;
    Ok(file.write_all(bytes)?)
}
