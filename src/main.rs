use sqlite_parcheck::{Outcome, check_file};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

const HELP: &str = "\
Checks SQLite database files for corruption, using all CPU cores.
Files are only read, never modified.

Usage: sqlite-parcheck [OPTIONS] FILE...

Options:
  -j, --threads N      number of threads (default: 4 per core, as some wait for the disk)
  -m, --max-errors N   errors to print per file (default: 100)
  -a, --accept-notes   exit with 0 even if the notes list something that was not checked
  -q, --quiet          print only problems
  -h, --help           show this help
  -V, --version        show the version

Exit status:
  0  everything was checked, and no corruption was found
  1  corruption was found
  2  no verdict: a file could not be checked, or only in part, or changed meanwhile
";

struct Args {
    threads: usize,
    max_errors: usize,
    quiet: bool,
    accept: bool,
    files: Vec<PathBuf>,
}

fn parse() -> Result<Option<Args>, String> {
    let mut a = Args { threads: 0, max_errors: 100, quiet: false, accept: false, files: vec![] };
    let mut it = std::env::args_os().skip(1);
    let mut only_files = false;
    while let Some(s) = it.next() {
        let number = |v: Option<std::ffi::OsString>| {
            v.and_then(|v| v.to_str()?.parse().ok()).ok_or_else(|| format!("{} needs a number", s.display()))
        };
        match s.to_str() {
            Some("--") if !only_files => only_files = true,
            Some("-h" | "--help") if !only_files => {
                print!("{HELP}");
                return Ok(None);
            }
            Some("-V" | "--version") if !only_files => {
                println!("sqlite-parcheck {}", env!("CARGO_PKG_VERSION"));
                return Ok(None);
            }
            Some("-a" | "--accept-notes") if !only_files => a.accept = true,
            Some("-q" | "--quiet") if !only_files => a.quiet = true,
            Some("-j" | "--threads") if !only_files => a.threads = number(it.next())?,
            Some("-m" | "--max-errors") if !only_files => a.max_errors = number(it.next())?,
            Some(o) if !only_files && o.starts_with("-j") => a.threads = number(Some(o[2..].into()))?,
            Some(o) if !only_files && o.starts_with("-m") => a.max_errors = number(Some(o[2..].into()))?,
            Some(o) if !only_files && o.starts_with('-') && o.len() > 1 => return Err(format!("unknown option {o}")),
            _ => a.files.push(s.into()),
        }
    }
    if a.files.is_empty() {
        return Err("no file given; see --help".into());
    }
    Ok(Some(a))
}

fn main() -> ExitCode {
    let args = match parse() {
        Ok(Some(a)) => a,
        Ok(None) => return ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("sqlite-parcheck: {e}");
            return ExitCode::from(2);
        }
    };
    let cores = std::thread::available_parallelism().map_or(1, usize::from);
    let threads = if args.threads == 0 { cores.max((4 * cores).min(64)) } else { args.threads };
    // Room for expressions as high as SQLite allows.
    let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).stack_size(8 << 20);
    if let Err(e) = pool.build_global() {
        eprintln!("sqlite-parcheck: cannot start threads: {e}");
        return ExitCode::from(2);
    }
    let mut status = 0u8;
    for f in &args.files {
        let start = Instant::now();
        let name = f.display();
        let Outcome { errors, error_count, notes, incomplete, stats, pages, changed } = match check_file(f) {
            Ok(o) => o,
            Err(e) => {
                eprintln!("{name}: cannot check: {e}");
                status = 2;
                continue;
            }
        };
        for e in errors.iter().take(args.max_errors) {
            println!("{name}: {e}");
        }
        if error_count > args.max_errors as u64 {
            println!("{name}: ... and {} more errors", error_count - args.max_errors as u64);
        }
        if !args.quiet || incomplete {
            for n in &notes {
                println!("{name}: note: {n}");
            }
        }
        if changed {
            eprintln!("{name}: the database changed during the check, so the result is not reliable");
            status = 2;
        } else if error_count > 0 {
            println!("{name}: CORRUPT, {error_count} errors");
            status = status.max(1);
        } else if incomplete {
            println!("{name}: INCOMPLETE, no errors found, but the notes list what could not be checked");
            if !args.accept {
                status = 2;
            }
        } else if !args.quiet {
            println!(
                "{name}: ok ({} tables, {} indexes, {} rows, {pages} pages in {:.2}s)",
                stats.tables,
                stats.indexes,
                stats.rows,
                start.elapsed().as_secs_f64()
            );
        }
    }
    ExitCode::from(status)
}
