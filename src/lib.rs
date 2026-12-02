//! cdrip as a library: the drive layer, disc IDs, AccurateRip, the secure read engine,
//! song mapping and the WAV/MP3 writers. The `cdrip` binary (src/main.rs) is the CLI on top;
//! external tools can depend on this crate for the same reading and output code.

pub mod accuraterip;
pub mod health;
pub mod meta;
pub mod musicbrainz;
pub mod offsets;
pub mod output;
pub mod ripper;
pub mod scsi;
pub mod songs;
pub mod toc;
