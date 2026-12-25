use sqlite_parcheck::{Options, Outcome, check_file_with, printable};
use std::io::{ErrorKind, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

const HELP: &str = "\
Checks SQLite database files for corruption, using all CPU cores.
Files are only read, never modified.

Usage: sqlite-parcheck [OPTIONS] FILE...

Options:
  -j, --threads N      number of threads (default: 4 per core up to 64, or 1 per core; at most 1000)
  -m, --max-errors N   errors to print per file (default: 100, at most 10,000)
  -a, --accept-notes   exit with 0 even if the notes list something that was not checked, such as
                       functions or virtual tables that only an application has; but not definitions
                       that cannot be read, or a file that is cut off, as those can be damage
  -f, --foreign-keys   also find rows whose foreign keys refer to missing rows, like
                       PRAGMA foreign_key_check. This is no corruption: SQLite allows it unless a
                       program turns foreign keys on
  -l, --lock           lock the database like a reader of SQLite, so that it does not change during the
                       check; others can still read, and write in WAL mode. If nobody has a database
                       in WAL mode open, it can change, which is noticed. On Windows, no other program
                       may have the database open, and others can only read it meanwhile
  -q, --quiet          print only problems; with -a, not the notes either
  -h, --help           show this help
  -V, --version        show the version

Exit status:
  0  everything was checked, and no corruption was found
  1  corruption was found, or with -f a violated foreign key
  2  no verdict: a file could not be checked, or only in part, or changed meanwhile
With several files, the highest of these.
";

/// Standard output. If nobody reads it any more, the exit status still counts.
#[derive(Default)]
struct Out {
    closed: bool,
    failed: bool,
}

impl Out {
    fn line(&mut self, line: std::fmt::Arguments) {
        if self.closed {
            return;
        }
        if let Err(e) = writeln!(std::io::stdout(), "{line}") {
            self.closed = true;
            if e.kind() != ErrorKind::BrokenPipe {
                self.failed = true;
                problem(format_args!("sqlite-parcheck: cannot write the results: {e}"));
            }
        }
    }
}

fn problem(line: std::fmt::Arguments) {
    // There is nowhere left to complain if this fails.
    let _ = writeln!(std::io::stderr(), "{line}");
}

struct Args {
    threads: usize,
    max_errors: usize,
    quiet: bool,
    accept: bool,
    lock: bool,
    foreign_keys: bool,
    files: Vec<PathBuf>,
}

/// The options, or what to print instead of a check.
fn parse() -> Result<Result<Args, String>, String> {
    let mut a = Args {
        threads: 0,
        max_errors: 100,
        quiet: false,
        accept: false,
        lock: false,
        foreign_keys: false,
        files: vec![],
    };
    let mut it = std::env::args_os().skip(1);
    let mut only_files = false;
    while let Some(s) = it.next() {
        let number = |v: Option<std::ffi::OsString>| {
            v.and_then(|v| v.to_str()?.parse().ok()).ok_or_else(|| format!("{} needs a number", s.display()))
        };
        match s.to_str() {
            Some("--") if !only_files => only_files = true,
            Some("-h" | "--help") if !only_files => {
                return Ok(Err(HELP.trim_end().to_string()));
            }
            Some("-V" | "--version") if !only_files => {
                return Ok(Err(format!("sqlite-parcheck {}", env!("CARGO_PKG_VERSION"))));
            }
            Some("-a" | "--accept-notes") if !only_files => a.accept = true,
            Some("-f" | "--foreign-keys") if !only_files => a.foreign_keys = true,
            Some("-l" | "--lock") if !only_files => a.lock = true,
            Some("-q" | "--quiet") if !only_files => a.quiet = true,
            Some("-j" | "--threads") if !only_files => a.threads = number(it.next())?,
            Some("-m" | "--max-errors") if !only_files => a.max_errors = number(it.next())?,
            Some(o) if !only_files && o.starts_with("--threads=") => a.threads = number(Some(o[10..].into()))?,
            Some(o) if !only_files && o.starts_with("--max-errors=") => a.max_errors = number(Some(o[13..].into()))?,
            Some(o) if !only_files && o.starts_with("-j") => a.threads = number(Some(o[2..].into()))?,
            Some(o) if !only_files && o.starts_with("-m") => a.max_errors = number(Some(o[2..].into()))?,
            Some(o) if !only_files && o.starts_with('-') && o.len() > 1 => return Err(format!("unknown option {o}")),
            _ => a.files.push(s.into()),
        }
    }
    if a.files.is_empty() {
        return Err("no file given; see --help".into());
    }
    Ok(Ok(a))
}

fn main() -> ExitCode {
    let args = match parse() {
        Ok(Ok(a)) => a,
        Ok(Err(text)) => {
            let mut out = Out::default();
            out.line(format_args!("{text}"));
            return ExitCode::from(if out.failed { 2 } else { 0 });
        }
        Err(e) => {
            problem(format_args!("sqlite-parcheck: {e}"));
            return ExitCode::from(2);
        }
    };
    if let Err(e) = sqlite_parcheck::start(args.threads) {
        problem(format_args!("sqlite-parcheck: {e}"));
        return ExitCode::from(2);
    }
    let options = Options { lock: args.lock, foreign_keys: args.foreign_keys };
    let mut status = 0u8;
    let mut out = Out::default();
    for f in &args.files {
        let start = Instant::now();
        let name = printable(f.display().to_string());
        let Outcome { errors, error_count, foreign_keys, notes, incomplete, suspicious, stats, pages, changed } =
            match check_file_with(f, options) {
                Ok(o) => o,
                Err(e) => {
                    problem(format_args!("{name}: cannot check: {e}"));
                    status = 2;
                    continue;
                }
            };
        let shown = errors.len().min(args.max_errors);
        for e in &errors[..shown] {
            out.line(format_args!("{name}: {e}"));
        }
        if error_count > shown as u64 {
            out.line(format_args!("{name}: ... and {} more errors", error_count - shown as u64));
        }
        let accepted = args.accept && error_count == 0 && !suspicious;
        if !args.quiet || incomplete && !accepted {
            for n in &notes {
                out.line(format_args!("{name}: note: {n}"));
            }
        }
        if changed {
            problem(format_args!("{name}: the database changed during the check, so the result is not reliable"));
            status = 2;
        } else if error_count > 0 {
            let what = if foreign_keys == error_count { "FOREIGN KEYS VIOLATED" } else { "CORRUPT" };
            out.line(format_args!("{name}: {what}, {error_count} error{}", if error_count == 1 { "" } else { "s" }));
            status = status.max(1);
        } else if incomplete && !(args.quiet && accepted) {
            let what = if args.accept && suspicious {
                "possible damage, which --accept-notes does not accept"
            } else {
                "what could not be checked"
            };
            out.line(format_args!("{name}: INCOMPLETE, no errors found, but the notes list {what}"));
            if !accepted {
                status = 2;
            }
        } else if !args.quiet {
            out.line(format_args!(
                "{name}: ok ({} tables, {} indexes, {} rows, {pages} pages in {:.2}s)",
                stats.tables,
                stats.indexes,
                stats.rows,
                start.elapsed().as_secs_f64()
            ));
        }
    }
    ExitCode::from(if out.failed { 2 } else { status })
}
