//! A tool to extract possible timestamp information from filenames and set EXIF and modified times accordingly.

extern crate alloc;

mod date_extractors;
mod errors;
mod exiftool;
mod logging;
mod pretty_duration;

use alloc::{collections::BTreeSet, sync::Arc};
use core::{
  iter,
  num::NonZero,
  str::FromStr as _,
  sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::{
  io::{self, Write as _},
  path::{Path, PathBuf},
  process::exit,
};

use anyhow::{Context as _, bail};
use chrono::{DateTime, Datelike, Local, NaiveDate, NaiveDateTime, NaiveTime, Timelike, Utc};
use clap::{Arg, ArgAction, command, value_parser};
use dua_core::MultiWalk;
use rayon::prelude::*;
use tracing::{Level, error, info, trace, warn};

use date_extractors::{ConfidentNaiveDateTime, DateConfidence, get_date_for_file};
use exiftool::{
  exiftool_writable_file_extensions, get_exif_date, has_exiftool, set_exif_date,
  wrap_with_exiftool_repair,
};

use crate::{
  errors::ErrorWithFilePath,
  logging::{ColorMode, setup_logging},
};

fn set_modified_time(
  file_path: &Path,
  date: &NaiveDateTime,
  process_state: &ProcessState,
) -> anyhow::Result<()> {
  if process_state.dry_run {
    info!(
      file_path = %file_path.display(),
      "Would set modified time to {}",
      date.format("%Y-%m-%d %H:%M:%S"),
    );
    return Ok(());
  }

  // TODO: https://doc.rust-lang.org/std/fs/fn.set_times.html once it is stabilized.
  let file = std::fs::File::open(file_path);
  let file = match file {
    Ok(file) => file,
    Err(e) => {
      return Err(anyhow::anyhow!(
        "\"{}\": Failed to open file: {}",
        file_path.display(),
        e
      ));
    },
  };

  let date_time = DateTime::<Utc>::from_naive_utc_and_offset(*date, Utc);
  file
    .set_modified(date_time.into())
    .context("Failed to set modified time")?;
  Ok(())
}

fn get_modified_time(file_path: &Path) -> Result<NaiveDateTime, ErrorWithFilePath> {
  let metadata = std::fs::metadata(file_path)
    .map_err(|e| ErrorWithFilePath::new(file_path, e).context("Failed to get metadata for file"))?;

  let modified_time = metadata.modified().map_err(|e| {
    ErrorWithFilePath::new(file_path, e).context("Failed to get modified time for file")
  })?;

  let modified_date_time = DateTime::<Utc>::from(modified_time);
  Ok(modified_date_time.naive_utc())
}

struct ProcessState {
  excluded_files: BTreeSet<PathBuf>,
  skip_hidden_files: bool,
  should_exit: AtomicBool,
  start_time: NaiveDateTime,
  dry_run: bool,
  modified_times_future_threshold: NaiveDateTime,
  exif_dates_future_threshold: NaiveDateTime,
  ignore_minor_exif_errors: bool,
  repair_exif_errors: bool,

  stat_folders_checked: AtomicUsize,
  stat_folders_skipped: AtomicUsize,
  stat_files_checked: AtomicUsize,
  stat_media_files_checked: AtomicUsize,
  stat_files_skipped: AtomicUsize,
  stat_files_errors: AtomicUsize,
  stat_exif_updated: AtomicUsize,
  stat_exif_overwritten: AtomicUsize,
  stat_modified_time_updated: AtomicUsize,
}

impl ProcessState {
  #[must_use]
  fn new(
    excluded_files: BTreeSet<PathBuf>,
    skip_hidden_files: bool,
    dry_run: bool,
    modified_times_future_threshold: NaiveDateTime,
    exif_dates_future_threshold: NaiveDateTime,
    ignore_minor_exif_errors: bool,
    repair_exif_errors: bool,
  ) -> Self {
    Self {
      excluded_files,
      skip_hidden_files,
      should_exit: AtomicBool::new(false),
      start_time: Local::now().naive_utc(),
      dry_run,
      modified_times_future_threshold,
      exif_dates_future_threshold,
      ignore_minor_exif_errors,
      repair_exif_errors,

      stat_folders_checked: AtomicUsize::new(0),
      stat_folders_skipped: AtomicUsize::new(0),
      stat_files_checked: AtomicUsize::new(0),
      stat_media_files_checked: AtomicUsize::new(0),
      stat_files_skipped: AtomicUsize::new(0),
      stat_files_errors: AtomicUsize::new(0),
      stat_exif_updated: AtomicUsize::new(0),
      stat_exif_overwritten: AtomicUsize::new(0),
      stat_modified_time_updated: AtomicUsize::new(0),
    }
  }

  fn pretty_print_stats(&self) -> Result<(), io::Error> {
    let folders_checked = self.stat_folders_checked.load(Ordering::Relaxed);
    let folders_skipped = self.stat_folders_skipped.load(Ordering::Relaxed);
    let files_checked = self.stat_files_checked.load(Ordering::Relaxed);
    let media_files_checked = self.stat_media_files_checked.load(Ordering::Relaxed);
    let files_skipped = self.stat_files_skipped.load(Ordering::Relaxed);
    let files_errors = self.stat_files_errors.load(Ordering::Relaxed);
    let exif_updated = self.stat_exif_updated.load(Ordering::Relaxed);
    let exif_overwritten = self.stat_exif_overwritten.load(Ordering::Relaxed);
    let modified_time_updated = self.stat_modified_time_updated.load(Ordering::Relaxed);

    // Acquire a lock on standard output for buffered writing
    let mut stdout = io::stdout().lock();

    writeln!(&mut stdout, "Statistics:")?;
    writeln!(&mut stdout, "  Folders checked: {folders_checked}")?;
    writeln!(&mut stdout, "  Folders skipped: {folders_skipped}")?;
    writeln!(&mut stdout, "  Files checked: {files_checked}")?;
    writeln!(&mut stdout, "  Media files checked: {media_files_checked}")?;
    writeln!(&mut stdout, "  Files skipped: {files_skipped}")?;
    writeln!(&mut stdout, "  Files with errors: {files_errors}")?;
    writeln!(&mut stdout, "  EXIF dates updated: {exif_updated}")?;
    writeln!(&mut stdout, "  EXIF dates overwritten: {exif_overwritten}")?;
    writeln!(
      &mut stdout,
      "  Modified times updated: {modified_time_updated}"
    )?;

    let std_duration = (Local::now().naive_utc() - self.start_time).to_std();
    if let Ok(std_duration) = std_duration {
      writeln!(
        &mut stdout,
        "  Time taken: {}",
        pretty_duration::pretty_duration(std_duration)
      )?;
    }

    Ok(())
  }
}

#[cfg(windows)]
#[must_use]
fn clone_io_error(e: &io::Error) -> io::Error {
  // OS errors can be reconstructed exactly (kind + message come from the code).
  if let Some(code) = e.raw_os_error() {
    return io::Error::from_raw_os_error(code);
  }
  match e.get_ref() {
    // Custom error: keep the kind and carry over the inner error's message.
    Some(inner) => io::Error::new(e.kind(), inner.to_string()),
    // Simple error (kind only, no payload).
    None => io::Error::from(e.kind()),
  }
}

#[cfg(windows)]
fn clone_io_result<T: Clone>(r: &Result<T, io::Error>) -> Result<T, io::Error> {
  match r {
    Ok(v) => Ok(v.clone()),
    Err(e) => Err(clone_io_error(e)),
  }
}

#[cfg_attr(not(windows), expect(clippy::unnecessary_wraps))]
fn is_hidden(entry: &dua_core::Entry) -> io::Result<bool> {
  // Unix convention: a leading dot in the file name (honored on all platforms)
  let is_dotfile = entry
    .path()
    .file_name()
    .and_then(|n| n.to_str())
    .is_some_and(|n| n.starts_with('.'));

  if is_dotfile {
    return Ok(true);
  }

  #[cfg(windows)]
  {
    use dua_core::FileAttributes;

    if let Some(meta) = entry.metadata.as_ref().map(clone_io_result).transpose()? {
      return Ok(meta.file_attributes().contains(FileAttributes::HIDDEN));
    }
  }

  Ok(false)
}

/// A marker type used to indicate that an operation should be cancelled.
#[derive(Debug, Clone, Copy)]
pub struct OperationCancelled;

fn check_root_dirs_recursive<P: AsRef<Path> + Sync>(
  root_dirs: &[P],
  process_state: &Arc<ProcessState>,
) {
  let mut root_walk = {
    let process_state = process_state.clone();

    let thread_count = std::thread::available_parallelism().map_or(4, NonZero::get);

    let multi_walk_builder = MultiWalk::prepare(
      thread_count,
      dua_core::Order::ParentFirst,
      dua_core::Options::default(),
    );
    let roots = root_dirs
      .iter()
      .inspect(|root_dir| {
        let root_dir = root_dir.as_ref();
        info!(
          file_path = %root_dir.display(),
          "Processing top level directory",
        );
      })
      .map(|path| path.as_ref().to_path_buf())
      .enumerate();
    let descend = move |_: usize, entry: &dua_core::Entry| {
      if process_state.should_exit.load(Ordering::Relaxed) {
        return false;
      }

      if process_state.skip_hidden_files {
        let is_hidden = match is_hidden(entry) {
          Ok(is_hidden) => is_hidden,
          Err(io_error) => {
            process_state
              .stat_files_errors
              .fetch_add(1, Ordering::Relaxed);
            let file_path = entry.path();
            error!(
              file_path = %file_path.display(),
              source = %io_error,
              "Failed to check if file is hidden",
            );
            return false;
          },
        };
        if is_hidden {
          return false;
        }
      }

      if is_excluded(&entry.path(), &process_state.excluded_files) {
        process_state
          .stat_folders_skipped
          .fetch_add(1, Ordering::Relaxed);
        return false;
      }

      true
    };
    multi_walk_builder.start_paths(roots, descend)
  };

  let _: Result<(), OperationCancelled> = iter::from_fn(|| root_walk.recv(None).transpose())
    .par_bridge()
    .try_for_each(|res| {
      if process_state.should_exit.load(Ordering::Relaxed) {
        return Err(OperationCancelled);
      }

      let (root_index, root_event) = match res {
        Ok(root_event_with_index) => root_event_with_index,
        Err(error) => {
          error!(source = %error, "Timeout while listing files");
          return Ok(());
        },
      };

      let root_dir = root_dirs[root_index].as_ref();

      let result_entries = match root_event {
        dua_core::RootEvent::Entries(result_entries) => result_entries,
        dua_core::RootEvent::WorkerFailed(e) => {
          error!(
            source = %e.io_error(),
            "File listing worker failed",
          );
          return Ok(());
        },
        dua_core::RootEvent::Finished => {
          process_state
            .stat_folders_checked
            .fetch_add(1, Ordering::Relaxed);
          info!(
            file_path = %root_dir.display(),
            "Finished top level directory",
          );
          return Ok(());
        },
      };

      for result_entry in result_entries {
        process_entry(process_state, root_dir, result_entry);
      }

      Ok(())
    });
}

fn process_entry(
  process_state: &ProcessState,
  root_dir: &Path,
  entry: Result<dua_core::Entry, dua_core::Error>,
) {
  let entry = match entry {
    Ok(entry) => entry,
    Err(e) => {
      error!(
        file_path = %e.path().unwrap_or(root_dir).display(),
        source = %e.io_error(),
        "Failed to read file entry while processing directory",
      );
      process_state
        .stat_files_errors
        .fetch_add(1, Ordering::Relaxed);
      return;
    },
  };

  let path = entry.path();
  if is_excluded(&path, &process_state.excluded_files) {
    process_state
      .stat_files_skipped
      .fetch_add(1, Ordering::Relaxed);
    return;
  }

  let file_type = entry.file_type;
  if file_type.is_dir()
        // Always process the root directory even if it is a symlink.
        || path == root_dir
  {
    process_state
      .stat_folders_checked
      .fetch_add(1, Ordering::Relaxed);
    trace!(
      file_path = %path.display(),
      "Processing directory",
    );
  } else if file_type.is_file() {
    check_file(&path, process_state);
  } else {
    process_state
      .stat_files_skipped
      .fetch_add(1, Ordering::Relaxed);
    if file_type.is_symlink() {
      warn!(
        file_path = %path.display(),
        "Skipping symbolic link",
      );
    } else {
      warn!(
          file_path = %path.display(),
          "Skipping non-file entry: {:#?}",
          file_type,
      );
    }
  }
}

const OLD_MODIFIED_TIME_THRESHOLD: NaiveDateTime = NaiveDateTime::new(
  NaiveDate::from_ymd_opt(1970, 1, 2).unwrap(),
  NaiveTime::from_hms_opt(0, 0, 0).unwrap(),
);

#[must_use]
fn get_confidence_of_naive(naive: &NaiveDateTime) -> DateConfidence {
  if *naive == OLD_MODIFIED_TIME_THRESHOLD {
    return DateConfidence::None;
  }
  if naive.second() != 0 {
    return DateConfidence::Second;
  }
  if naive.minute() != 0 {
    return DateConfidence::Minute;
  }
  if naive.hour() != 0 {
    return DateConfidence::Hour;
  }
  if naive.day() != 1 {
    return DateConfidence::Day;
  }
  if naive.month() != 1 {
    return DateConfidence::Month;
  }
  if naive.year() % 10 != 0 {
    return DateConfidence::Year;
  }
  DateConfidence::Decade
}

#[must_use]
fn is_excluded(path: &Path, excluded: &BTreeSet<PathBuf>) -> bool {
  path.ancestors().any(|ancestor| excluded.contains(ancestor))
}

macro_rules! dyn_event {
    ($lvl:ident, $($arg:tt)+) => {
        match $lvl {
            ::tracing::Level::TRACE => ::tracing::trace!($($arg)+),
            ::tracing::Level::DEBUG => ::tracing::debug!($($arg)+),
            ::tracing::Level::INFO => ::tracing::info!($($arg)+),
            ::tracing::Level::WARN => ::tracing::warn!($($arg)+),
            ::tracing::Level::ERROR => ::tracing::error!($($arg)+),
        }
    };
}

fn check_file(file_path: &Path, process_state: &ProcessState) {
  trace!(
    file_path = %file_path.display(),
    "Processing file",
  );
  process_state
    .stat_files_checked
    .fetch_add(1, Ordering::Relaxed);
  if let Err(errors) = process_file(file_path, process_state) {
    if errors.len() == 1 {
      error!(
        file_path = %file_path.display(),
        source = ?errors[0],
        "Failed to process file",
      );
    } else {
      error!(
          file_path = %file_path.display(),
          error_count = errors.len(),
          errors = ?errors,
          "Failed to process file",
      );
    }

    process_state
      .stat_files_errors
      .fetch_add(1, Ordering::Relaxed);
  }
}

fn process_file(
  file_path: &Path,
  process_state: &ProcessState,
) -> Result<(), Vec<ErrorWithFilePath>> {
  let mut errors = Vec::<ErrorWithFilePath>::new();

  let mut new_file_modified_time = None;
  let mut new_exif_date = None;

  let original_file_modified_time = match get_modified_time(file_path) {
    Ok(modified_time) => Some(modified_time),
    Err(e) => {
      errors.push(e);
      None
    },
  };
  let mut original_exif_date = None;
  let mut guessed_date = None;

  if let Some(original_file_modified_time) = original_file_modified_time {
    // check if the original modified time is in the future
    if original_file_modified_time > process_state.modified_times_future_threshold {
      info!(
        file_path = %file_path.display(),
        "File has a modified time in the future: {}",
        original_file_modified_time.format("%Y-%m-%d %H:%M:%S"),
      );
      new_file_modified_time = Some(process_state.start_time);
    }
    // check if the original modified time is before 1970-01-02
    else if original_file_modified_time < OLD_MODIFIED_TIME_THRESHOLD {
      info!(
        file_path = %file_path.display(),
        "File has a modified time before 1970-01-02: {}.",
        original_file_modified_time.format("%Y-%m-%d %H:%M:%S"),
      );
      new_file_modified_time = Some(OLD_MODIFIED_TIME_THRESHOLD);
    }
  }

  let file_extension = file_path
    .extension()
    .and_then(|ext| ext.to_str())
    .map(str::to_ascii_uppercase);

  // check that exif tool can work with this file type
  let exiftool_writable_file_extensions = match exiftool_writable_file_extensions() {
    Ok(exts) => exts,
    Err(e) => {
      errors.push(ErrorWithFilePath::new(file_path, e));
      return Err(errors);
    },
  };
  if file_extension.is_some_and(|ext| exiftool_writable_file_extensions.contains(&ext)) {
    // We are dealing with a file type that exiftool can write to.
    process_state
      .stat_media_files_checked
      .fetch_add(1, Ordering::Relaxed);

    // guess the date from the file path
    let file_name = file_path
      .file_name()
      .expect("File name should be present")
      .to_string_lossy();
    guessed_date =
      get_date_for_file(file_path, &file_name, process_state.start_time).or_else(|| {
        let folder_path = file_path.parent()?;
        let folder_name = folder_path
          .file_name()
          .expect("Folder name should be present")
          .to_string_lossy();
        get_date_for_file(folder_path, &folder_name, process_state.start_time)
      });

    if let Some(guessed_date) = guessed_date {
      trace!(
        file_path = %file_path.display(),
        "Guessed date from file name: {} (confidence: {:?})",
        guessed_date.date.format("%Y-%m-%d %H:%M:%S"),
        guessed_date.confidence,
      );
    }

    // get the original exif date and its confidence
    let get_exif_date_result = wrap_with_exiftool_repair(
      file_path,
      process_state.repair_exif_errors,
      process_state.dry_run,
      || get_exif_date(file_path, process_state.ignore_minor_exif_errors),
    );
    original_exif_date = match get_exif_date_result {
      // successfully got an exif date
      Ok(Some(date)) => Some(ConfidentNaiveDateTime::new(
        date,
        get_confidence_of_naive(&date),
      )),
      // The file has no EXIF date set.
      Ok(None) => None,
      Err(e) => {
        // Failed to get EXIF date, likely due to EXIF errors.
        errors.push(e);
        None
      },
    };

    if let Some(original_exif_date) = original_exif_date {
      trace!(
        file_path = %file_path.display(),
        "Original EXIF date: {} (confidence: {:?})",
        original_exif_date.date.format("%Y-%m-%d %H:%M:%S"),
        original_exif_date.confidence,
      );
    }
  }

  // fix future exif dates
  if let Some(original_exif_date) = original_exif_date
    && original_exif_date.date > process_state.exif_dates_future_threshold
  {
    info!(
      file_path = %file_path.display(),
      "File has an EXIF date in the future: {}. Setting it to the current time.",
      original_exif_date,
    );
    new_exif_date = Some(ConfidentNaiveDateTime::new(
      process_state.start_time,
      DateConfidence::None,
    ));
  }

  if let Some(original_exif_date) = original_exif_date {
    if let Some(guessed_date) = guessed_date
      && guessed_date.confidence > original_exif_date.confidence
      && guessed_date.date != original_exif_date.date
    {
      new_exif_date = Some(guessed_date);
    }
  } else {
    new_exif_date = new_exif_date.or(guessed_date);
  }

  if original_exif_date.is_none() && new_exif_date.is_none() && guessed_date.is_none() {
    let digit_count_in_file_name = file_path
      .file_name()
      .expect("File name should be present")
      .to_string_lossy()
      .chars()
      .filter(char::is_ascii_digit)
      .count();
    let log_level = if digit_count_in_file_name > 4 {
      Level::DEBUG
    } else {
      Level::TRACE
    };
    dyn_event!(
      log_level,
      file_path = %file_path.display(),
      "The file does not have an existing EXIF date, and no date could be guessed from the file name."
    );
  }

  // overwrite or set the EXIF date
  if let Some(new_exif_date) = new_exif_date {
    if let Some(original_exif_date) = original_exif_date {
      info!(
        file_path = %file_path.display(),
        "Overwriting EXIF date {} (confidence: {:?}) with new EXIF date {} (confidence: {:?})",
        original_exif_date.date.format("%Y-%m-%d %H:%M:%S"),
        original_exif_date.confidence,
        new_exif_date.date.format("%Y-%m-%d %H:%M:%S"),
        new_exif_date.confidence,
      );
    } else {
      info!(
        file_path = %file_path.display(),
        "Setting EXIF date to new EXIF date {} (confidence: {:?})",
        new_exif_date.date.format("%Y-%m-%d %H:%M:%S"),
        new_exif_date.confidence,
      );
    }

    // write the new exif date
    let set_exif_date_result = wrap_with_exiftool_repair(
      file_path,
      process_state.repair_exif_errors,
      process_state.dry_run,
      || {
        set_exif_date(
          file_path,
          &new_exif_date.date,
          process_state.dry_run,
          process_state.ignore_minor_exif_errors,
        )
      },
    )
    .with_context(|| {
      if let Some(original_exif_date) = original_exif_date {
        format!(
          "Failed to overwrite EXIF date {original_exif_date} with new EXIF date {new_exif_date}",
        )
      } else {
        format!("Failed to set EXIF date to new EXIF date {new_exif_date}")
      }
    });
    match set_exif_date_result {
      // update the statistics
      Ok(()) => {
        if original_exif_date.is_some() {
          process_state
            .stat_exif_overwritten
            .fetch_add(1, Ordering::Relaxed);
        } else {
          process_state
            .stat_exif_updated
            .fetch_add(1, Ordering::Relaxed);
        }
      },
      Err(e) => {
        errors.push(ErrorWithFilePath::new(file_path, e));
      },
    }
  }

  // overwrite the modified time
  if let Some(new_file_modified_time) = new_file_modified_time {
    if let Err(e) = set_modified_time(file_path, &new_file_modified_time, process_state) {
      errors.push(ErrorWithFilePath::new(file_path, e));
    }
    process_state
      .stat_modified_time_updated
      .fetch_add(1, Ordering::Relaxed);
  }

  if errors.is_empty() {
    Ok(())
  } else {
    Err(errors)
  }
}

#[must_use]
fn new_argparser() -> clap::Command {
  command!()
  .about("Extracts possible timestamp information from filenames and sets EXIF and modified times accordingly.")
  .arg(
    Arg::new("flagged_files")
    .long("files")
    .help("Files or directories to process")
    .num_args(1..)
    .value_name("files")
    .value_parser(value_parser!(PathBuf)),
  )
  .arg(
    Arg::new("positional_files")
    .help("Files or directories to process")
    .num_args(1..)
    .value_name("files")
    .value_parser(value_parser!(PathBuf)),
  )
  .arg(
    Arg::new("exclude-files")
    .long("exclude-files")
    .help("Files or directories to exclude")
    .num_args(1..)
    .value_name("excluded files")
    .value_parser(value_parser!(PathBuf)),
  )
  .arg(
    Arg::new("log-level")
    .long("log-level")
    .help("Log level")
    .value_name("log level")
    .value_parser(["TRACE", "DEBUG", "INFO", "WARNING", "ERROR"]),
  )
  .arg(
    Arg::new("color")
      .long("color")
      .value_name("when")
      .value_parser(["always", "auto", "never"])
      .default_value("auto"),
  )
  .arg(
    Arg::new("fix-future-modified-times")
    .long("fix-future-modified-times")
    .help("Fix modified times that are this many days in the future")
    .value_name("days into the future")
    .value_parser(value_parser!(u64)),
  )
  .arg(
    Arg::new("fix-future-exif-dates")
    .long("fix-future-exif-dates")
    .help("Fix exif dates that are this many days in the future")
    .value_name("days into the future")
    .value_parser(value_parser!(u64)),
  )
  .arg(
    Arg::new("dry-run")
    .long("dry-run")
    .help("Perform a dry run")
    .action(ArgAction::SetTrue),
  )
  .arg(
    Arg::new("print-supported-file-extensions")
    .long("print-supported-file-extensions")
    .help("Print the list of supported file extensions")
    .action(ArgAction::SetTrue),
  )
  .arg(
    Arg::new("no-print-stats")
    .long("no-print-stats")
    .help("Do not print final statistics")
    .action(ArgAction::SetTrue),
  )
  .arg(
    Arg::new("skip-hidden-files")
    .long("skip-hidden-files")
    .help("Skip hidden files")
    .action(ArgAction::SetTrue),
  )
  .arg(
    Arg::new("ignore-minor-exif-errors")
    .long("ignore-minor-exif-errors")
    .help("Ignore minor EXIF errors")
    .action(ArgAction::SetTrue),
  )
  .arg(
    Arg::new("repair-exif-errors")
    .long("repair-exif-errors")
    .help("Attempt to repair EXIF errors if exiftool fails to read or write EXIF data. This can fix some errors but may also cause data loss, so use with caution.")
    .action(ArgAction::SetTrue),
  )
}

fn main() -> anyhow::Result<()> {
  let matches = new_argparser().get_matches();

  let color_mode = matches
    .get_one::<String>("color")
    .map(|color_mode| {
      ColorMode::from_str(color_mode).expect("Clap should only accept valid color modes")
    })
    .unwrap_or_default();

  // set the correct log level
  let log_level = matches
    .get_one::<String>("log-level")
    .and_then(|level| Level::from_str(level).ok());
  setup_logging(log_level, color_mode);

  let flagged_files = matches
    .get_many::<PathBuf>("flagged_files")
    .unwrap_or_default();
  let positonal_files = matches
    .get_many::<PathBuf>("positional_files")
    .unwrap_or_default();
  let files = flagged_files.chain(positonal_files);

  let excluded_files_denorm = matches
    .get_many::<PathBuf>("exclude-files")
    .unwrap_or_default();

  // normalize the excluded files by converting them to absolute paths
  let mut excluded_files = BTreeSet::new();
  for path in excluded_files_denorm {
    // The excluded file might not exist so we use absolute instead.
    let absolute_path = std::path::absolute(path).context(format!(
      "\"{}\": Failed to get absolute path for excluded file",
      path.display()
    ))?;

    // verify that the absolute path does not contain any components that are "..", as this could cause issues
    if absolute_path
      .components()
      .any(|component| component.as_os_str() == "..")
    {
      bail!(
        "\"{}\": Excluded file path must not contain any '..' components",
        path.display()
      );
    }
    excluded_files.insert(absolute_path);
  }

  if !has_exiftool() {
    error!("exiftool is not installed. Make sure it is installed and in your PATH.");
    exit(1);
  }

  let fix_future_modified_times_day_offset =
    matches.get_one::<u64>("fix-future-modified-times").copied();
  let modified_times_future_threshold = fix_future_modified_times_day_offset
    .and_then(|invalid_modified_times_days| {
      Local::now()
        .naive_utc()
        .checked_add_days(chrono::Days::new(invalid_modified_times_days))
    })
    .unwrap_or(NaiveDateTime::MAX);

  let fix_future_exif_dates_day_offset = matches.get_one::<u64>("fix-future-exif-dates").copied();
  let exif_dates_future_threshold = fix_future_exif_dates_day_offset
    .and_then(|invalid_exif_dates_days| {
      Local::now()
        .naive_utc()
        .checked_add_days(chrono::Days::new(invalid_exif_dates_days))
    })
    .unwrap_or(NaiveDateTime::MAX);

  let dry_run = matches.get_one::<bool>("dry-run").copied().unwrap_or(false);
  let print_supported_file_extensions = matches
    .get_one::<bool>("print-supported-file-extensions")
    .copied()
    .unwrap_or(false);
  let print_stats = !matches
    .get_one::<bool>("no-print-stats")
    .copied()
    .unwrap_or(false);
  let skip_hidden_files = matches
    .get_one::<bool>("skip-hidden-files")
    .copied()
    .unwrap_or(false);
  let ignore_minor_exif_errors = matches
    .get_one::<bool>("ignore-minor-exif-errors")
    .copied()
    .unwrap_or(false);
  let repair_exif_errors = matches
    .get_one::<bool>("repair-exif-errors")
    .copied()
    .unwrap_or(false);

  if print_supported_file_extensions {
    // Acquire a lock on standard output for buffered writing
    let mut stdout = io::stdout().lock();

    writeln!(&mut stdout, "Supported file extensions:")?;
    let items_per_line = 10;
    for (i, extension) in exiftool_writable_file_extensions()?.iter().enumerate() {
      if i % items_per_line == 0 {
        write!(&mut stdout, "  ")?;
      }
      write!(&mut stdout, "{extension} ")?;
      if (i + 1) % items_per_line == 0 {
        writeln!(&mut stdout)?;
      }
    }
    writeln!(&mut stdout, "\n")?;
  }

  let process_state = Arc::new(ProcessState::new(
    excluded_files,
    skip_hidden_files,
    dry_run,
    modified_times_future_threshold,
    exif_dates_future_threshold,
    ignore_minor_exif_errors,
    repair_exif_errors,
  ));

  let ctrlc_process_state = process_state.clone();
  ctrlc::set_handler(move || {
    println!("\nReceived Ctrl+C! Exiting...");
    ctrlc_process_state
      .should_exit
      .store(true, Ordering::Relaxed);
  })
  .expect("Error setting Ctrl+C handler");

  let root_dirs: Vec<_> = files
    .par_bridge()
    .filter_map(|file_path| {
      // directories are handed back and collected for the recursive pass
      if file_path.is_dir() {
        return Some(file_path);
      }

      if is_excluded(file_path, &process_state.excluded_files) {
        process_state
          .stat_files_skipped
          .fetch_add(1, Ordering::Relaxed);
      } else {
        check_file(file_path, &process_state);
      }

      None
    })
    .collect();

  check_root_dirs_recursive(&root_dirs, &process_state);

  if print_stats {
    process_state.pretty_print_stats()?;
  }

  let stat_files_errors = process_state.stat_files_errors.load(Ordering::Relaxed);
  if stat_files_errors > 0 {
    error!(
      "Finished processing with {stat_files_errors} files that had errors. Check the logs for more details.",
    );
    exit(1);
  }

  Ok(())
}
