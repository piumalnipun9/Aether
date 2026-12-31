// SPDX-License-Identifier: GPL-3.0-or-later

//! The file chooser of the Aether desktop.
//!
//! Apps ask xdg-desktop-portal for their Open and Save dialogs, which asks this, which opens
//! the file explorer (<https://github.com/AlexMedela/file-explorer>) as a picker:
//! `file-explorer --pick file|files|dir|save --out FILE [PATH]`. That writes the chosen paths
//! to `FILE`, one per line, or nothing when it was cancelled.

use std::{
    collections::HashMap,
    env,
    ffi::{OsStr, OsString},
    os::unix::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
};

use anyhow::Context;
use async_process::Command;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_encode};
use zbus::{
    ObjectServer,
    zvariant::{OwnedObjectPath, OwnedValue, Value},
};

const NAME: &str = "org.freedesktop.impl.portal.desktop.aether";
const PATH: &str = "/org/freedesktop/portal/desktop";

const SUCCESS: u32 = 0;
const CANCELLED: u32 = 1;
const FAILED: u32 = 2;

/// Everything but these is escaped in a file URI.
const ESCAPED: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'/')
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

type Options = HashMap<String, OwnedValue>;
type Response = (u32, HashMap<String, Value<'static>>);

/// A dialog that's open, which the app can close.
struct Request {
    close: async_channel::Sender<()>,
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Request")]
impl Request {
    fn close(&self) {
        let _ = self.close.try_send(());
    }
}

struct FileChooser;

#[zbus::interface(name = "org.freedesktop.impl.portal.FileChooser")]
impl FileChooser {
    async fn open_file(
        &self,
        #[zbus(object_server)] server: &ObjectServer,
        handle: OwnedObjectPath,
        _app_id: String,
        _parent_window: String,
        _title: String,
        options: Options,
    ) -> Response {
        let mode = if flag(&options, "directory") {
            "dir"
        } else if flag(&options, "multiple") {
            "files"
        } else {
            "file"
        };
        let start = path(&options, "current_folder");
        respond(pick(server, handle, mode, start).await)
    }

    async fn save_file(
        &self,
        #[zbus(object_server)] server: &ObjectServer,
        handle: OwnedObjectPath,
        _app_id: String,
        _parent_window: String,
        _title: String,
        options: Options,
    ) -> Response {
        let start = save_start(&options, &home());
        respond(pick(server, handle, "save", Some(start)).await)
    }

    async fn save_files(
        &self,
        #[zbus(object_server)] server: &ObjectServer,
        handle: OwnedObjectPath,
        _app_id: String,
        _parent_window: String,
        _title: String,
        options: Options,
    ) -> Response {
        let start = path(&options, "current_folder");
        let picked = pick(server, handle, "dir", start).await;
        respond(picked.map(|folders| match folders.first() {
            Some(folder) => files_in(folder, &names(&options)),
            None => Vec::new(),
        }))
    }
}

fn flag(options: &Options, name: &str) -> bool {
    options
        .get(name)
        .and_then(|value| bool::try_from(value).ok())
        .unwrap_or(false)
}

/// The portal sends paths as bytes ending with a zero.
fn to_path(mut bytes: Vec<u8>) -> Option<PathBuf> {
    while bytes.last() == Some(&0) {
        bytes.pop();
    }
    (!bytes.is_empty()).then(|| OsString::from_vec(bytes).into())
}

fn path(options: &Options, name: &str) -> Option<PathBuf> {
    to_path(Vec::try_from(options.get(name)?.try_clone().ok()?).ok()?)
}

fn names(options: &Options) -> Vec<PathBuf> {
    options
        .get("files")
        .and_then(|files| Vec::<Vec<u8>>::try_from(files.try_clone().ok()?).ok())
        .unwrap_or_default()
        .into_iter()
        .filter_map(to_path)
        .collect()
}

fn home() -> PathBuf {
    env::var_os("HOME").map_or_else(|| "/".into(), PathBuf::from)
}

/// The file to suggest saving to, or just a folder when the app has no name for it.
fn save_start(options: &Options, home: &Path) -> PathBuf {
    if let Some(file) = path(options, "current_file") {
        return file;
    }
    let folder = path(options, "current_folder").unwrap_or_else(|| {
        let downloads = home.join("Downloads");
        if downloads.is_dir() { downloads } else { home.to_owned() }
    });
    // Only its last part, so that an app can't suggest somewhere else with it.
    match options
        .get("current_name")
        .and_then(|name| <&str>::try_from(name).ok())
        .and_then(|name| Path::new(name).file_name())
    {
        Some(name) => folder.join(name),
        None => folder,
    }
}

/// Where to put files with these names in `folder`, without replacing what's there.
fn files_in(folder: &Path, names: &[PathBuf]) -> Vec<PathBuf> {
    let mut files = Vec::<PathBuf>::new();
    for name in names.iter().filter_map(|name| name.file_name()) {
        let free = |path: &PathBuf| path.symlink_metadata().is_err() && !files.contains(path);
        let stem = Path::new(name).file_stem().unwrap_or(name);
        let file = std::iter::once(folder.join(name))
            .chain((1..).map(|n| {
                let mut other = stem.to_owned();
                other.push(format!(" ({n})"));
                if let Some(extension) = Path::new(name).extension() {
                    other.push(".");
                    other.push(extension);
                }
                folder.join(other)
            }))
            .find(free)
            .expect("there's always another number");
        files.push(file);
    }
    files
}

fn uri(path: &Path) -> String {
    format!(
        "file://{}",
        percent_encode(path.as_os_str().as_bytes(), ESCAPED)
    )
}

fn respond(picked: anyhow::Result<Vec<PathBuf>>) -> Response {
    match picked {
        Ok(paths) if paths.is_empty() => (CANCELLED, HashMap::new()),
        Ok(paths) => {
            let uris = paths.iter().map(|path| uri(path)).collect::<Vec<_>>();
            let results = HashMap::from([
                ("uris".to_owned(), Value::from(uris)),
                ("writable".to_owned(), Value::from(true)),
            ]);
            (SUCCESS, results)
        }
        Err(err) => {
            eprintln!("couldn't pick a file: {err:#}");
            (FAILED, HashMap::new())
        }
    }
}

/// The file explorer, which `AETHER_FILE_PICKER` overrides.
fn picker() -> OsString {
    if let Some(picker) = env::var_os("AETHER_FILE_PICKER") {
        return picker;
    }
    let app_image = home().join(".local/bin/file-explorer.AppImage");
    if app_image.exists() {
        app_image.into()
    } else {
        "file-explorer".into()
    }
}

/// Opens the picker, and waits for what's chosen. That's nothing if it was cancelled.
async fn pick(
    server: &ObjectServer,
    handle: OwnedObjectPath,
    mode: &str,
    start: Option<PathBuf>,
) -> anyhow::Result<Vec<PathBuf>> {
    let (close, closed) = async_channel::bounded(1);
    server.at(&handle, Request { close }).await?;
    let picked = run_picker(&picker(), mode, start, closed).await;
    server.remove::<Request, _>(&handle).await?;
    picked
}

async fn run_picker(
    picker: &OsStr,
    mode: &str,
    start: Option<PathBuf>,
    closed: async_channel::Receiver<()>,
) -> anyhow::Result<Vec<PathBuf>> {
    let out = tempfile::NamedTempFile::new()?;
    let mut command = Command::new(picker);
    command
        .env("SDL_VIDEO_DRIVER", "wayland")
        .args(["--pick", mode, "--out"])
        .arg(out.path())
        .kill_on_drop(true);
    if let Some(start) = start {
        command.arg(start);
    }
    let mut child = command
        .spawn()
        .with_context(|| format!("failed to start {}", picker.display()))?;

    let status = futures_lite::future::or(async { Some(child.status().await) }, async {
        let _ = closed.recv().await;
        None
    })
    .await;
    let Some(status) = status else {
        let _ = child.kill();
        return Ok(Vec::new());
    };

    let chosen = std::fs::read(out.path())?;
    let status = status?;
    if chosen.is_empty() && !status.success() {
        anyhow::bail!("the file explorer stopped with {status}");
    }
    Ok(chosen
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| OsStr::from_bytes(line).into())
        .collect())
}

fn main() -> anyhow::Result<()> {
    futures_lite::future::block_on(async {
        let _connection = zbus::connection::Builder::session()?
            .serve_at(PATH, FileChooser)?
            .name(NAME)?
            .build()
            .await?;
        std::future::pending::<()>().await;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value(value: impl Into<Value<'static>>) -> OwnedValue {
        value.into().try_into().unwrap()
    }

    #[test]
    fn uris_are_escaped() {
        assert_eq!(uri(Path::new("/a b/é#1.txt")), "file:///a%20b/%C3%A9%231.txt");
    }

    #[test]
    fn suggests_where_to_save() {
        let home = Path::new("/nowhere");
        let mut options = Options::new();
        assert_eq!(save_start(&options, home), home);
        options.insert("current_name".into(), value("../x/a.txt"));
        assert_eq!(save_start(&options, home), home.join("a.txt"));
        options.insert("current_folder".into(), value(b"/tmp\0".to_vec()));
        assert_eq!(save_start(&options, home), Path::new("/tmp/a.txt"));
        options.insert("current_file".into(), value(b"/srv/b.txt\0".to_vec()));
        assert_eq!(save_start(&options, home), Path::new("/srv/b.txt"));
    }

    #[test]
    fn saving_many_replaces_nothing() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "").unwrap();
        let names = ["a.txt", "a.txt", "../b"].map(PathBuf::from);
        assert_eq!(
            files_in(dir.path(), &names),
            ["a (1).txt", "a (2).txt", "b"].map(|name| dir.path().join(name))
        );
    }
}
