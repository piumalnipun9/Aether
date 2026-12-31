// SPDX-License-Identifier: GPL-3.0-or-later

//! The settings app of the Aether desktop.
//!
//! It's a normal Wayland app. What it shows and changes belongs to the compositor's shell,
//! which it asks over a socket.

mod about;

use std::{
    cell::RefCell,
    collections::hash_map::DefaultHasher,
    env, fs,
    hash::{Hash, Hasher},
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    process::ExitCode,
    rc::Rc,
    sync::{Arc, Mutex, mpsc},
    thread,
    time::Duration,
};

use aether_common::{Colors, Page, Request, Rgb, SETTINGS_APP_ID, Snapshot, matching_topics};
use anyhow::Context;
use image::{ImageReader, RgbaImage, imageops::FilterType};
use slint::{
    Color, ComponentHandle, Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString,
    VecModel,
};

slint::include_modules!();

/// How often the shell is asked how things are.
const POLL_INTERVAL: Duration = Duration::from_millis(250);

/// The size of wallpapers when they're being chosen from.
const THUMBNAIL_WIDTH: u32 = 480;
const THUMBNAIL_HEIGHT: u32 = 270;
/// How round their corners are, which is as much as their outline in the UI.
const THUMBNAIL_RADIUS: f32 = THUMBNAIL_WIDTH as f32 * 0.06;
/// How many wallpapers are opened at once. Large ones take a lot of memory.
const THUMBNAIL_THREADS: usize = 3;

/// The connection to the shell.
struct Shell {
    writer: UnixStream,
    reader: BufReader<UnixStream>,
}

impl Shell {
    fn connect() -> anyhow::Result<Self> {
        let display = env::var("WAYLAND_DISPLAY").context("WAYLAND_DISPLAY isn't set")?;
        let path = aether_common::socket_path(&display).context("XDG_RUNTIME_DIR isn't set")?;
        let writer = UnixStream::connect(&path)
            .with_context(|| format!("can't reach the shell at {}", path.display()))?;
        let reader = BufReader::new(writer.try_clone()?);
        Ok(Self { writer, reader })
    }

    /// Sends `request` and gives back the line that answers it.
    fn ask(&mut self, request: &Request) -> anyhow::Result<String> {
        let mut line = serde_json::to_string(request)?;
        line.push('\n');
        self.writer.write_all(line.as_bytes())?;

        let mut answer = String::new();
        if self.reader.read_line(&mut answer)? == 0 {
            anyhow::bail!("the shell went away");
        }
        Ok(answer)
    }

    fn snapshot(&mut self) -> anyhow::Result<(String, Snapshot)> {
        let line = self.ask(&Request::Snapshot)?;
        let snapshot = serde_json::from_str(&line)?;
        Ok((line, snapshot))
    }
}

#[derive(Clone)]
enum Thumbnail {
    Loading,
    Loaded(Image),
    Failed,
}

/// The models the UI's lists show, and what's needed to keep them up to date.
struct Lists {
    networks: Rc<VecModel<NetworkItem>>,
    bluetooth_devices: Rc<VecModel<BluetoothItem>>,
    sinks: Rc<VecModel<SinkItem>>,
    outputs: Rc<VecModel<OutputItem>>,
    wallpapers: Rc<VecModel<WallpaperItem>>,
    /// The wallpapers there are, sorted by path.
    thumbnails: RefCell<Vec<(PathBuf, Thumbnail)>>,
    current_wallpaper: RefCell<Option<PathBuf>>,
    /// Whether wallpapers were looked for.
    wallpapers_requested: RefCell<bool>,
}

impl Lists {
    fn show_wallpapers(&self) {
        let current = self.current_wallpaper.borrow();
        update_model(
            &self.wallpapers,
            self.thumbnails
                .borrow()
                .iter()
                .map(|(path, thumbnail)| WallpaperItem {
                    path: path.to_string_lossy().as_ref().into(),
                    thumbnail: match thumbnail {
                        Thumbnail::Loaded(image) => image.clone(),
                        Thumbnail::Loading | Thumbnail::Failed => Image::default(),
                    },
                    loaded: matches!(thumbnail, Thumbnail::Loaded(_)),
                    failed: matches!(thumbnail, Thumbnail::Failed),
                    active: Some(path) == current.as_ref(),
                })
                .collect(),
        );
    }
}

fn update_model<T: Clone + PartialEq + 'static>(model: &VecModel<T>, rows: Vec<T>) {
    if model.row_count() != rows.len() {
        model.set_vec(rows);
        return;
    }
    for (index, row) in rows.into_iter().enumerate() {
        if model.row_data(index).as_ref() != Some(&row) {
            model.set_row_data(index, row);
        }
    }
}

/// Sizes the arrangement preview to fit all of `outputs`.
fn show_arrangement(ui: &SettingsApp, outputs: &[aether_common::Output]) {
    let left = outputs.iter().map(|o| o.x).min().unwrap_or_default();
    let top = outputs.iter().map(|o| o.y).min().unwrap_or_default();
    let right = outputs
        .iter()
        .map(|o| o.x + o.width)
        .max()
        .unwrap_or_default();
    let bottom = outputs
        .iter()
        .map(|o| o.y + o.height)
        .max()
        .unwrap_or_default();
    ui.set_arrangement(Arrangement {
        left,
        top,
        width: right - left,
        height: bottom - top,
    });
}

/// The displays as the app shows them.
fn shown_outputs(model: &VecModel<OutputItem>) -> Vec<aether_common::Output> {
    model
        .iter()
        .map(|item| aether_common::Output {
            name: item.name.to_string(),
            resolution: item.resolution.to_string(),
            scale: item.scale.into(),
            x: item.x,
            y: item.y,
            width: item.width,
            height: item.height,
        })
        .collect()
}

fn to_ui_page(page: Page) -> SettingsPage {
    match page {
        Page::Network => SettingsPage::Network,
        Page::Devices => SettingsPage::Devices,
        Page::Display => SettingsPage::Display,
        Page::Style => SettingsPage::Style,
        Page::Sound => SettingsPage::Sound,
        Page::Notifications => SettingsPage::Notifications,
        Page::Battery => SettingsPage::Battery,
        Page::About => SettingsPage::About,
    }
}

fn from_ui_page(page: SettingsPage) -> Page {
    match page {
        SettingsPage::Network => Page::Network,
        SettingsPage::Devices => Page::Devices,
        SettingsPage::Display => Page::Display,
        SettingsPage::Style => Page::Style,
        SettingsPage::Sound => Page::Sound,
        SettingsPage::Notifications => Page::Notifications,
        SettingsPage::Battery => Page::Battery,
        SettingsPage::About => Page::About,
    }
}

fn apply_colors(ui: &SettingsApp, colors: &Colors) {
    let color = |[red, green, blue]: Rgb| Color::from_rgb_u8(red, green, blue);
    let theme = Theme::get(ui);
    theme.set_surface(color(colors.surface));
    theme.set_primary(color(colors.primary));
    theme.set_on_primary(color(colors.on_primary));
    theme.set_accent(color(colors.accent));
    theme.set_on_surface(color(colors.on_surface));
    theme.set_on_surface_variant(color(colors.on_surface_variant));
    theme.set_error(color(colors.error));
}

fn show_topics(query: &str, topics: &VecModel<TopicItem>) {
    update_model(
        topics,
        matching_topics(query.trim().to_lowercase().as_str())
            .into_iter()
            .map(|topic| TopicItem {
                page: to_ui_page(topic.page),
                title: topic.title.into(),
                subtitle: topic.subtitle.into(),
            })
            .collect(),
    );
}

/// A small version of the image at `path` for choosing it, which is kept in `cache_dir`.
fn thumbnail(path: &Path, cache_dir: Option<&Path>) -> anyhow::Result<RgbaImage> {
    let cached = cache_dir.and_then(|dir| Some(dir.join(cache_name(path)?)));
    if let Some(cached) = &cached
        && let Ok(image) = image::open(cached)
        && (image.width(), image.height()) == (THUMBNAIL_WIDTH, THUMBNAIL_HEIGHT)
    {
        return Ok(image.into_rgba8());
    }

    let mut thumbnail = ImageReader::open(path)?
        .with_guessed_format()?
        .decode()?
        .resize_to_fill(THUMBNAIL_WIDTH, THUMBNAIL_HEIGHT, FilterType::Triangle)
        .into_rgba8();
    round_corners(&mut thumbnail, THUMBNAIL_RADIUS);

    if let Some(cached) = &cached
        && let Err(err) = save(&thumbnail, cached)
    {
        // It's only slower the next time.
        eprintln!("aether-settings: can't keep {}: {err:#}", cached.display());
    }
    Ok(thumbnail)
}

/// Writes `image` such that nobody sees half of it.
fn save(image: &RgbaImage, path: &Path) -> anyhow::Result<()> {
    let dir = path.parent().context("no directory")?;
    fs::create_dir_all(dir)?;
    let partial = path.with_extension(format!("{}.part", std::process::id()));
    image.save_with_format(&partial, image::ImageFormat::Png)?;
    fs::rename(partial, path)?;
    Ok(())
}

/// The file name for the thumbnail of `path`, which is another one if the image changes.
fn cache_name(path: &Path) -> Option<String> {
    let metadata = fs::metadata(path).ok()?;
    let mut hasher = DefaultHasher::new();
    path.hash(&mut hasher);
    metadata.len().hash(&mut hasher);
    metadata.modified().ok()?.hash(&mut hasher);
    Some(format!("{:016x}.png", hasher.finish()))
}

fn cache_dir() -> Option<PathBuf> {
    env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .or_else(|| Some(PathBuf::from(env::var_os("HOME")?).join(".cache")))
        .map(|dir| dir.join("aether/thumbnails"))
}

/// Makes the corners of `image` transparent, because the software renderer can't clip them.
fn round_corners(image: &mut RgbaImage, radius: f32) {
    let (width, height) = (image.width() as f32, image.height() as f32);
    for (x, y, pixel) in image.enumerate_pixels_mut() {
        let (x, y) = (x as f32 + 0.5, y as f32 + 0.5);
        // How far it is past the center of the closest corner's circle.
        let dx = (radius - x).max(x - (width - radius)).max(0.0);
        let dy = (radius - y).max(y - (height - radius)).max(0.0);
        let coverage = (radius - dx.hypot(dy) + 0.5).clamp(0.0, 1.0);
        pixel.0[3] = (f32::from(pixel.0[3]) * coverage).round() as u8;
    }
}

fn is_image(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            matches!(
                extension.to_lowercase().as_str(),
                "jpg" | "jpeg" | "png" | "webp"
            )
        })
}

/// Shows the wallpapers to choose from right away, and small versions of them as they get done.
fn find_wallpapers(ui: slint::Weak<SettingsApp>, lists: &Lists) {
    if lists.wallpapers_requested.replace(true) {
        return;
    }

    let mut dirs = lists
        .current_wallpaper
        .borrow()
        .iter()
        .filter_map(|path| Some(path.parent()?.to_owned()))
        .collect::<Vec<_>>();
    if let Some(home) = env::var_os("HOME") {
        dirs.push(PathBuf::from(home).join("Pictures/Wallpapers"));
    }
    dirs.sort();
    dirs.dedup();

    let mut paths = dirs
        .iter()
        .filter_map(|dir| fs::read_dir(dir).ok())
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| is_image(path))
        .collect::<Vec<_>>();
    paths.sort();

    *lists.thumbnails.borrow_mut() = paths
        .iter()
        .map(|path| (path.clone(), Thumbnail::Loading))
        .collect();
    lists.show_wallpapers();

    let cache_dir = cache_dir();
    let queue = Arc::new(Mutex::new(paths.into_iter()));
    for _ in 0..THUMBNAIL_THREADS {
        let ui = ui.clone();
        let queue = queue.clone();
        let cache_dir = cache_dir.clone();
        thread::spawn(move || {
            loop {
                let Some(path) = queue.lock().ok().and_then(|mut queue| queue.next()) else {
                    return;
                };
                let pixels = thumbnail(&path, cache_dir.as_deref())
                    .inspect_err(|err| {
                        eprintln!("aether-settings: can't open {}: {err:#}", path.display());
                    })
                    .ok();
                let shown = ui.upgrade_in_event_loop(move |_| show_thumbnail(&path, pixels));
                if shown.is_err() {
                    return;
                }
            }
        });
    }
}

/// Shows the small version of the wallpaper at `path`, or that there's none.
fn show_thumbnail(path: &Path, pixels: Option<RgbaImage>) {
    LISTS.with_borrow(|lists| {
        let Some(lists) = lists else {
            return;
        };
        let thumbnail = pixels.map_or(Thumbnail::Failed, |pixels| {
            Thumbnail::Loaded(Image::from_rgba8(
                SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
                    pixels.as_raw(),
                    pixels.width(),
                    pixels.height(),
                ),
            ))
        });
        for (other, shown) in lists.thumbnails.borrow_mut().iter_mut() {
            if other == path {
                *shown = thumbnail.clone();
            }
        }
        lists.show_wallpapers();
    });
}

thread_local! {
    static LISTS: RefCell<Option<Rc<Lists>>> = const { RefCell::new(None) };
}

fn open_page(ui: &SettingsApp, lists: &Lists, requests: &mpsc::Sender<Request>, page: Page) {
    ui.set_page(to_ui_page(page));
    ui.set_detail_open(true);
    let _ = requests.send(Request::Showing(page));
    if page == Page::Style {
        find_wallpapers(ui.as_weak(), lists);
    }
}

fn apply_snapshot(
    ui: &SettingsApp,
    lists: &Lists,
    requests: &mpsc::Sender<Request>,
    snapshot: Snapshot,
) {
    apply_colors(ui, &snapshot.colors);

    ui.set_error(snapshot.error.unwrap_or_default().into());
    ui.set_wifi_enabled(snapshot.wifi_enabled);
    ui.set_bluetooth_enabled(snapshot.bluetooth_enabled);
    ui.set_brightness(
        snapshot
            .brightness
            .map_or(-1.0, |percent| percent as f32 / 100.0),
    );
    ui.set_dark(snapshot.dark);
    ui.set_night_light(snapshot.night_light);
    ui.set_night_light_available(snapshot.night_light_available);
    ui.set_volume(
        snapshot
            .volume
            .map_or(0.0, |percent| percent as f32 / 100.0),
    );
    ui.set_muted(snapshot.muted);
    ui.set_mic_muted(snapshot.mic_muted);
    ui.set_do_not_disturb(snapshot.do_not_disturb);
    ui.set_notification_count(snapshot.notification_count as i32);
    ui.set_battery_percent(
        snapshot
            .battery
            .map_or(-1, |battery| battery.percent.into()),
    );
    ui.set_battery_state(
        match snapshot.battery {
            Some(battery) if battery.charging => "Plugged in",
            _ => "On battery",
        }
        .into(),
    );
    ui.set_power_saver(snapshot.power_saver == Some(true));
    ui.set_power_saver_available(snapshot.power_saver.is_some());
    ui.set_stay_awake(snapshot.stay_awake);
    ui.set_rounded_corners(snapshot.rounded_corners);
    ui.set_blur(snapshot.blur);

    update_model(
        &lists.outputs,
        snapshot
            .outputs
            .iter()
            .map(|output| OutputItem {
                name: output.name.as_str().into(),
                resolution: output.resolution.as_str().into(),
                scale: output.scale as f32,
                x: output.x,
                y: output.y,
                width: output.width,
                height: output.height,
            })
            .collect(),
    );
    show_arrangement(ui, &snapshot.outputs);
    update_model(
        &lists.networks,
        snapshot
            .networks
            .iter()
            .map(|network| NetworkItem {
                ssid: network.ssid.as_str().into(),
                bars: network.bars.into(),
                secured: network.secured,
                active: network.active,
                known: network.known,
                connecting: network.connecting,
                in_range: network.in_range,
            })
            .collect(),
    );
    update_model(
        &lists.bluetooth_devices,
        snapshot
            .bluetooth_devices
            .iter()
            .map(|device| BluetoothItem {
                id: device.id.as_str().into(),
                name: device.name.as_str().into(),
                icon: device.icon.as_str().into(),
                connected: device.connected,
                paired: device.paired,
                connecting: device.connecting,
                battery: device.battery.map_or(-1, i32::from),
            })
            .collect(),
    );
    update_model(
        &lists.sinks,
        snapshot
            .sinks
            .iter()
            .map(|sink| SinkItem {
                name: sink.name.as_str().into(),
                description: sink.description.as_str().into(),
                active: sink.active,
            })
            .collect(),
    );

    if *lists.current_wallpaper.borrow() != snapshot.wallpaper {
        *lists.current_wallpaper.borrow_mut() = snapshot.wallpaper;
        lists.show_wallpapers();
    }

    if let Some(page) = snapshot.page {
        open_page(ui, lists, requests, page);
    }
}

/// Keeps the UI up with the shell, and sends it what the UI asks for.
fn talk_to_shell(
    mut shell: Shell,
    requests: mpsc::Receiver<Request>,
    ui: slint::Weak<SettingsApp>,
) {
    let mut last_line = String::new();

    loop {
        match requests.recv_timeout(POLL_INTERVAL) {
            Ok(request) => {
                if shell.ask(&request).is_err() {
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => (),
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }

        let Ok((line, snapshot)) = shell.snapshot() else {
            break;
        };
        if line == last_line {
            continue;
        }
        last_line = line;

        let applied = ui.upgrade_in_event_loop(move |ui| {
            REQUESTS.with_borrow(|requests| {
                LISTS.with_borrow(|lists| {
                    if let (Some(requests), Some(lists)) = (requests, lists) {
                        apply_snapshot(&ui, lists, requests, snapshot);
                    }
                });
            });
        });
        if applied.is_err() {
            return;
        }
    }

    // There's nothing to show without the shell.
    let _ = slint::invoke_from_event_loop(|| {
        let _ = slint::quit_event_loop();
    });
}

thread_local! {
    static REQUESTS: RefCell<Option<mpsc::Sender<Request>>> = const { RefCell::new(None) };
}

fn run() -> anyhow::Result<()> {
    let mut args = env::args().skip(1);
    let mut page = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--page" => {
                let name = args.next().context("--page needs a page")?;
                page = Some(Page::from_name(&name).with_context(|| format!("no page {name}"))?);
            }
            other => anyhow::bail!("unknown argument {other}"),
        }
    }

    // The window only appears when its colors are known.
    let mut shell = Shell::connect()?;
    let (_, snapshot) = shell.snapshot()?;

    let ui = SettingsApp::new()?;
    // This needs the backend that creating the UI chooses, and comes before the window shows.
    slint::set_xdg_app_id(SETTINGS_APP_ID)?;

    let (requests, request_receiver) = mpsc::channel();

    let topics = Rc::new(VecModel::default());
    ui.set_topics(ModelRc::from(topics.clone()));
    let lists = Rc::new(Lists {
        networks: Rc::new(VecModel::default()),
        bluetooth_devices: Rc::new(VecModel::default()),
        sinks: Rc::new(VecModel::default()),
        outputs: Rc::new(VecModel::default()),
        wallpapers: Rc::new(VecModel::default()),
        thumbnails: RefCell::default(),
        current_wallpaper: RefCell::default(),
        wallpapers_requested: RefCell::default(),
    });
    ui.set_networks(ModelRc::from(lists.networks.clone()));
    ui.set_bluetooth_devices(ModelRc::from(lists.bluetooth_devices.clone()));
    ui.set_sinks(ModelRc::from(lists.sinks.clone()));
    ui.set_outputs(ModelRc::from(lists.outputs.clone()));
    ui.set_wallpapers(ModelRc::from(lists.wallpapers.clone()));
    ui.set_about(ModelRc::from(Rc::new(VecModel::from(
        about::system_info()
            .into_iter()
            .map(|(title, value)| InfoItem {
                title: title.into(),
                value: value.into(),
            })
            .collect::<Vec<_>>(),
    ))));
    LISTS.set(Some(lists.clone()));
    REQUESTS.set(Some(requests.clone()));

    let send = |request: Request| {
        let requests = requests.clone();
        move || {
            let _ = requests.send(request.clone());
        }
    };
    let send_text = |make: fn(String) -> Request| {
        let requests = requests.clone();
        move |text: SharedString| {
            let _ = requests.send(make(text.into()));
        }
    };
    let send_percent = |make: fn(u8) -> Request| {
        let requests = requests.clone();
        move |value: f32| {
            let _ = requests.send(make((value * 100.0).round() as u8));
        }
    };

    ui.on_closed(|| {
        let _ = slint::quit_event_loop();
    });
    ui.on_wifi_toggled(send(Request::ToggleWifi));
    ui.on_bluetooth_toggled(send(Request::ToggleBluetooth));
    ui.on_dark_toggled(send(Request::ToggleDark));
    ui.on_night_light_toggled(send(Request::ToggleNightLight));
    ui.on_mute_toggled(send(Request::ToggleMute));
    ui.on_mic_toggled(send(Request::ToggleMicrophone));
    ui.on_do_not_disturb_toggled(send(Request::ToggleDoNotDisturb));
    ui.on_notifications_cleared(send(Request::ClearNotifications));
    ui.on_power_saver_toggled(send(Request::TogglePowerSaver));
    ui.on_stay_awake_toggled(send(Request::ToggleStayAwake));
    ui.on_rounded_corners_toggled(send(Request::ToggleRoundedCorners));
    ui.on_blur_toggled(send(Request::ToggleBlur));
    ui.on_network_clicked(send_text(|ssid| Request::ClickNetwork { ssid }));
    ui.on_network_forgotten(send_text(|ssid| Request::ForgetWifi { ssid }));
    ui.on_bluetooth_clicked(send_text(|id| Request::ClickBluetooth { id }));
    ui.on_bluetooth_forgotten(send_text(|id| Request::ForgetBluetooth { id }));
    ui.on_sink_chosen(send_text(Request::SetSink));
    ui.on_brightness_changed(send_percent(Request::SetBrightness));
    ui.on_volume_changed(send_percent(Request::SetVolume));
    ui.on_password_entered({
        let requests = requests.clone();
        move |ssid, password| {
            let _ = requests.send(Request::ConnectWifi {
                ssid: ssid.into(),
                password: password.into(),
            });
        }
    });
    ui.on_scale_chosen({
        let requests = requests.clone();
        move |output, scale| {
            let _ = requests.send(Request::SetScale {
                output: output.into(),
                scale,
            });
        }
    });
    ui.on_display_moved({
        let requests = requests.clone();
        let lists = lists.clone();
        let ui_handle = ui.as_weak();
        move |name, x, y| {
            let Some(ui) = ui_handle.upgrade() else {
                return;
            };
            let mut outputs = shown_outputs(&lists.outputs);
            let positions = aether_common::displays::arrange(&outputs, &name, x, y);

            // Show it right away instead of when the compositor says it's done.
            for output in &mut outputs {
                if let Some(position) = positions.iter().find(|p| p.name == output.name) {
                    output.x = position.x;
                    output.y = position.y;
                }
            }
            for (index, output) in outputs.iter().enumerate() {
                if let Some(mut item) = lists.outputs.row_data(index) {
                    item.x = output.x;
                    item.y = output.y;
                    lists.outputs.set_row_data(index, item);
                }
            }
            show_arrangement(&ui, &outputs);

            let _ = requests.send(Request::ArrangeDisplays(positions));
        }
    });
    ui.on_wallpaper_chosen({
        let requests = requests.clone();
        move |path| {
            let _ = requests.send(Request::SetWallpaper(path.as_str().into()));
        }
    });
    ui.on_query_changed({
        let topics = topics.clone();
        move |query| show_topics(&query, &topics)
    });
    ui.on_page_chosen({
        let ui = ui.as_weak();
        let lists = lists.clone();
        let requests = requests.clone();
        move |page| {
            if let Some(ui) = ui.upgrade() {
                open_page(&ui, &lists, &requests, from_ui_page(page));
            }
        }
    });

    show_topics("", &topics);
    apply_snapshot(&ui, &lists, &requests, snapshot);
    open_page(&ui, &lists, &requests, page.unwrap_or(Page::Network));
    // Started by itself, it starts from the list when there's only room for one thing.
    ui.set_detail_open(page.is_some());
    ui.invoke_focus_search();

    thread::spawn({
        let ui = ui.as_weak();
        move || talk_to_shell(shell, request_receiver, ui)
    });

    ui.run()?;
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("aether-settings: {err:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corners_are_round() {
        let mut image = RgbaImage::from_pixel(100, 60, image::Rgba([9, 9, 9, 255]));
        round_corners(&mut image, 10.0);
        for (x, y) in [(0, 0), (99, 0), (0, 59), (99, 59)] {
            assert_eq!(image.get_pixel(x, y).0[3], 0);
        }
        for (x, y) in [(50, 0), (0, 30), (99, 30), (50, 59), (10, 10)] {
            assert_eq!(image.get_pixel(x, y).0[3], 255);
        }
    }

    #[test]
    fn thumbnails_are_kept() {
        let dir = env::temp_dir().join(format!("aether-thumbnails-{}", std::process::id()));
        let cache = dir.join("cache");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("wallpaper.png");
        RgbaImage::from_pixel(960, 600, image::Rgba([1, 2, 3, 255]))
            .save(&path)
            .unwrap();

        let made = thumbnail(&path, Some(&cache)).unwrap();
        assert_eq!(fs::read_dir(&cache).unwrap().count(), 1);
        assert_eq!(thumbnail(&path, Some(&cache)).unwrap(), made);
        assert!(thumbnail(&dir.join("missing.png"), Some(&cache)).is_err());

        fs::remove_dir_all(dir).unwrap();
    }
}
