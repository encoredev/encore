//! Process log files: both halves of their on-disk contract.
//!
//! The process manager writes each process's stdout and stderr to one file
//! with a [`Writer`]; the log collector reads it with a [`Follower`].
//!
//! - **Lines.** One [CRI line](format_line) per record:
//!   `<time> <stdout|stderr> <P|F> <content>\n`.
//! - **Names.** A process's file is [`file_name`]: `<escaped name>.log`;
//!   [`unit_name`] maps a name back. Its rotated files are `.log.1`,
//!   `.log.2`, … numbered in rotation order, the highest the newest
//!   ([`rotated_path`], [`rotated_files`]).
//! - **Writing.** A [`Writer`] appends lines, rotates by size by renaming the
//!   file to the next number and removing the oldest past its `keep`, never
//!   splits a line across files, and ends a line torn by a failed write
//!   before the next.
//! - **Following.** A [`Follower`] follows the file by identity across
//!   renames, finishes a rotated file before the next, and counts the
//!   rotated files removed before it read them.

mod follow;
mod id;
mod line;
mod name;
mod write;

pub use follow::{Follower, GONE_POLLS, Lines, Losses, MAX_UNTERMINATED};
pub use line::{CriLine, Stream, format_line, parse_line};
pub use name::{file_name, rotated_files, rotated_path, unit_name};
pub use write::Writer;
