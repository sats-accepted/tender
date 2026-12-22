//! Spec 01, The web bridge: compiles the page with `tsc` and writes the table of the files the
//! bridge serves, `$OUT_DIR/assets.rs`.

use std::error::Error;
use std::ffi::OsStr;
use std::fmt;
use std::fmt::Write as _;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, ExitStatus};
use std::{env, fs};

/// The page's files served as they are, beside the compiled scripts.
const STATIC: [(&str, &str, &str); 2] = [
    ("/", "index.html", "text/html; charset=utf-8"),
    ("/style.css", "style.css", "text/css; charset=utf-8"),
];
const SCRIPT: &str = "text/javascript; charset=utf-8";

#[derive(Debug)]
enum BuildError {
    Copy {
        from: PathBuf,
        to: PathBuf,
        source: io::Error,
    },
    Env(&'static str),
    List {
        dir: PathBuf,
        source: io::Error,
    },
    NotUtf8(PathBuf),
    NoTsc(io::Error),
    Tsc(ExitStatus),
    Write {
        path: PathBuf,
        source: io::Error,
    },
}

impl fmt::Display for BuildError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Copy { from, to, .. } => {
                write!(f, "copying {} to {}", from.display(), to.display())
            }
            Self::Env(name) => write!(f, "reading {name}, which cargo sets for a build script"),
            Self::List { dir, .. } => write!(f, "listing {}", dir.display()),
            Self::NotUtf8(path) => write!(f, "{} is not a UTF-8 path", path.display()),
            Self::NoTsc(_) => f.write_str(
                "running tsc, TypeScript's compiler, which builds the page: enter the dev shell",
            ),
            Self::Tsc(status) => write!(f, "tsc -b tsconfig.json compiling the page: {status}"),
            Self::Write { path, .. } => write!(f, "writing {}", path.display()),
        }
    }
}

impl Error for BuildError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Copy { source, .. }
            | Self::List { source, .. }
            | Self::NoTsc(source)
            | Self::Write { source, .. } => Some(source),
            Self::Env(_) | Self::NotUtf8(_) | Self::Tsc(_) => None,
        }
    }
}

fn var(name: &'static str) -> Result<PathBuf, BuildError> {
    env::var_os(name)
        .map(PathBuf::from)
        .ok_or(BuildError::Env(name))
}

fn entries(dir: &Path) -> Result<Vec<PathBuf>, BuildError> {
    let list = |source| BuildError::List {
        dir: dir.to_path_buf(),
        source,
    };
    let mut paths = fs::read_dir(dir)
        .map_err(list)?
        .map(|entry| entry.map(|entry| entry.path()).map_err(list))
        .collect::<Result<Vec<_>, _>>()?;
    paths.sort();
    Ok(paths)
}

/// Copies the page's sources, leaving out what a compile in place left: tsc writes beside its
/// tsconfig, and cargo's source must stay as it is.
fn copy(from: &Path, to: &Path) -> Result<(), BuildError> {
    let failed = |source| BuildError::Copy {
        from: from.to_path_buf(),
        to: to.to_path_buf(),
        source,
    };
    if from.is_dir() {
        fs::create_dir_all(to).map_err(failed)?;
        entries(from)?
            .iter()
            .filter(|path| !matches!(path.file_name().and_then(OsStr::to_str), Some("build")))
            .try_for_each(|path| copy(path, &to.join(path.file_name().unwrap_or_default())))
    } else {
        fs::copy(from, to).map(drop).map_err(failed)
    }
}

/// The compiled scripts under `dir`, as their served path and file.
fn scripts(dir: &Path, served: &str) -> Result<Vec<(String, PathBuf)>, BuildError> {
    entries(dir)?
        .into_iter()
        .try_fold(Vec::new(), |mut found, path| {
            let name = path
                .file_name()
                .and_then(OsStr::to_str)
                .ok_or_else(|| BuildError::NotUtf8(path.clone()))?
                .to_string();
            if path.is_dir() {
                found.extend(scripts(&path, &format!("{served}{name}/"))?);
            } else if path.extension() == Some(OsStr::new("js")) {
                found.push((format!("{served}{name}"), path));
            }
            Ok(found)
        })
}

fn entry(served: &str, content_type: &str, file: &Path) -> Result<String, BuildError> {
    let file = file
        .to_str()
        .ok_or_else(|| BuildError::NotUtf8(file.to_path_buf()))?;
    Ok(format!(
        "    crate::admit::Asset {{ path: {served:?}, content_type: {content_type:?}, \
         body: include_bytes!({file:?}) }},\n"
    ))
}

#[expect(
    clippy::disallowed_macros,
    reason = "cargo shows a failed build script's stderr"
)]
fn main() -> ExitCode {
    build().map_or_else(
        |error| {
            let causes = std::iter::successors(error.source(), |&cause| cause.source()).fold(
                String::new(),
                |mut text, cause| {
                    // Writing to a String cannot fail.
                    let _ = write!(text, ": {cause}");
                    text
                },
            );
            eprintln!("error: {error}{causes}");
            ExitCode::FAILURE
        },
        |()| ExitCode::SUCCESS,
    )
}

#[expect(
    clippy::disallowed_macros,
    reason = "cargo reads a build script's directives from its stdout"
)]
fn build() -> Result<(), BuildError> {
    let page = var("CARGO_MANIFEST_DIR")?.join("page");
    let out = var("OUT_DIR")?;
    let built = out.join("page");
    println!("cargo::rerun-if-changed=page");
    match fs::remove_dir_all(&built) {
        Err(source) if source.kind() != io::ErrorKind::NotFound => {
            return Err(BuildError::Write {
                path: built,
                source,
            });
        }
        Err(_) | Ok(()) => {}
    }
    copy(&page, &built)?;
    let status = Command::new("tsc")
        .arg("-b")
        .arg(built.join("tsconfig.json"))
        .status()
        .map_err(BuildError::NoTsc)?;
    if !status.success() {
        return Err(BuildError::Tsc(status));
    }
    let table = STATIC
        .iter()
        .map(|&(served, file, content_type)| entry(served, content_type, &built.join(file)))
        .chain(
            scripts(&built.join("build"), "/")?
                .iter()
                .map(|(served, file)| entry(served, SCRIPT, file)),
        )
        .try_fold("&[\n".to_string(), |table, line| {
            line.map(|line| table + &line)
        })?
        + "]\n";
    let path = out.join("assets.rs");
    fs::write(&path, table).map_err(|source| BuildError::Write { path, source })
}
