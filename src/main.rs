//! sys2mic — forward system audio into a virtual microphone (PipeWire / PulseAudio).
//!
//! Graph built while running:
//!
//!   [output device].monitor ──loopback (system vol)──┐
//!                                                     ├──> sys2mic_mix (null sink)
//!   [real microphone] ───────loopback (mic vol)──────┘          │
//!                                                     sys2mic_mix.monitor
//!                                                               │
//!                                               remap-source "System-to-Mic"  <── pick this in Discord/OBS/etc.

use eframe::egui;
use serde_json::Value;
use std::{
    fs,
    io::Read,
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicU32, Ordering},
        Arc, Mutex,
    },
};

const MIX_SINK: &str = "sys2mic_mix";
const VMIC: &str = "sys2mic_mic";
const APPS_SINK: &str = "sys2mic_apps"; // selected apps are linked in here (only-selected-apps mode)
const TAG: &str = "sys2mic";

// ---------- pactl helpers ----------

fn pactl(args: &[&str]) -> Result<String, String> {
    let out = Command::new("pactl")
        .args(args)
        .output()
        .map_err(|e| format!("cannot run pactl: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        Err(format!(
            "pactl {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

fn pactl_json(what: &str) -> Vec<Value> {
    pactl(&["-f", "json", "list", what])
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
}

fn load_module(name: &str, args: &[String]) -> Result<u32, String> {
    let mut a = vec!["load-module", name];
    a.extend(args.iter().map(|s| s.as_str()));
    pactl(&a)?
        .parse::<u32>()
        .map_err(|e| format!("bad module id for {name}: {e}"))
}

/// Unload any module left over from an earlier run (e.g. after a crash), except `keep`.
fn cleanup_stale(keep: &[u32]) {
    // JSON module listing has no index field, so use the short text form: "<id>\t<name>\t<args>".
    let list = pactl(&["list", "short", "modules"]).unwrap_or_default();
    let mut ids: Vec<u32> = list
        .lines()
        .filter(|l| l.contains(TAG))
        .filter_map(|l| l.split('\t').next()?.parse().ok())
        .filter(|id| !keep.contains(id))
        .collect();
    ids.sort_unstable_by(|a, b| b.cmp(a)); // loopbacks first, null sink last
    for id in ids {
        let _ = pactl(&["unload-module", &id.to_string()]);
    }
}

fn sink_input_of_module(module: u32) -> Option<u64> {
    pactl_json("sink-inputs").into_iter().find_map(|si| {
        let owner = si["owner_module"]
            .as_str()
            .and_then(|s| s.parse::<u32>().ok())
            .or_else(|| si["owner_module"].as_u64().map(|v| v as u32));
        (owner == Some(module)).then(|| si["index"].as_u64()).flatten()
    })
}

#[derive(Clone, PartialEq)]
struct Device {
    name: String,
    desc: String,
}

fn list_outputs() -> Vec<Device> {
    pactl_json("sinks")
        .into_iter()
        .filter_map(|s| {
            let name = s["name"].as_str()?.to_string();
            if name.contains(TAG) {
                return None;
            }
            Some(Device {
                desc: s["description"].as_str().unwrap_or(&name).to_string(),
                name,
            })
        })
        .collect()
}

fn list_mics() -> Vec<Device> {
    pactl_json("sources")
        .into_iter()
        .filter_map(|s| {
            let name = s["name"].as_str()?.to_string();
            let is_monitor = name.ends_with(".monitor")
                || s["properties"]["device.class"].as_str() == Some("monitor");
            if is_monitor || name.contains(TAG) {
                return None;
            }
            Some(Device {
                desc: s["description"].as_str().unwrap_or(&name).to_string(),
                name,
            })
        })
        .collect()
}

// ---------- per-app capture (PipeWire) ----------
//
// In "only selected apps" mode the chosen apps' playback ports get *extra* links into the
// APPS_SINK null sink (via pw-link). The app keeps playing to your speakers untouched;
// everything else (e.g. the game you're talking in) never reaches the virtual mic.

#[derive(Clone, PartialEq)]
struct AppInfo {
    key: String,   // what we save: process binary, else app name
    label: String, // what we show
    playing: bool, // has a playback stream right now (vs. just connected to the sound server)
}

/// Desktop/sound plumbing that talks to PipeWire but never plays anything worth sending.
const NOT_APPS: &[&str] = &[
    "pipewire", "pipewire-pulse", "wireplumber", "pulseaudio", "kwin_wayland", "kwin_x11", "kded5",
    "kded6", "plasmashell", "gnome-shell", "gsd-media-keys", "xdg-desktop-portal", "xdg-desktop-portal-kde",
    "xdg-desktop-portal-gnome", "pw-dump", "pw-link", "pw-cli", "pw-top", "pactl", "parec", "pacat",
    "pavucontrol", "pavucontrol-qt", "kmix",
];

fn pw_dump() -> Option<Vec<Value>> {
    let out = Command::new("pw-dump").output().ok()?;
    if !out.status.success() {
        return None;
    }
    serde_json::from_slice::<Value>(&out.stdout).ok()?.as_array().cloned()
}

fn obj_type(o: &Value) -> &str {
    o["type"].as_str().unwrap_or("").rsplit(':').next().unwrap_or("")
}

/// client id → process binary; streams from ALSA apps don't carry the binary themselves.
fn client_bins(dump: &[Value]) -> Vec<(u64, String)> {
    dump.iter()
        .filter(|o| obj_type(o) == "Client")
        .filter_map(|c| {
            let b = c["info"]["props"]["application.process.binary"].as_str().filter(|b| !b.is_empty())?;
            Some((c["id"].as_u64()?, b.to_string()))
        })
        .collect()
}

/// The app behind a playback-stream node, or None for non-streams and our own loopbacks.
fn stream_app(node: &Value, bins: &[(u64, String)]) -> Option<AppInfo> {
    let p = &node["info"]["props"];
    if p["media.class"].as_str() != Some("Stream/Output/Audio") {
        return None;
    }
    let s = |k: &str| p[k].as_str().filter(|v| !v.is_empty());
    if [s("media.name"), s("application.name"), s("node.name")]
        .iter()
        .any(|v| v.is_some_and(|v| v.contains(TAG)))
    {
        return None;
    }
    let client_bin = p["client.id"]
        .as_u64()
        .and_then(|id| bins.iter().find(|(c, _)| *c == id))
        .map(|(_, b)| b.as_str());
    let key = s("application.process.binary").or(client_bin).or(s("application.name")).or(s("node.name"))?;
    Some(AppInfo { key: key.to_string(), label: s("application.name").unwrap_or(key).to_string(), playing: true })
}

/// Every app connected to the sound server — playing or silent (e.g. Chrome with no tab playing).
fn list_apps(dump: &[Value]) -> Vec<AppInfo> {
    let bins = client_bins(dump);
    let mut apps: Vec<AppInfo> = vec![];
    for app in dump.iter().filter(|o| obj_type(o) == "Node").filter_map(|n| stream_app(n, &bins)) {
        if !apps.iter().any(|a| a.key == app.key) {
            apps.push(app);
        }
    }
    for c in dump.iter().filter(|o| obj_type(o) == "Client") {
        let p = &c["info"]["props"];
        let Some(bin) = p["application.process.binary"].as_str().filter(|b| !b.is_empty()) else { continue };
        if NOT_APPS.contains(&bin) || bin.contains(TAG) {
            continue;
        }
        // clients are often named like "Google Chrome input"; keep the plain app name
        let name = p["application.name"].as_str().unwrap_or("").trim();
        let name = name.strip_suffix(" input").or(name.strip_suffix(" output")).unwrap_or(name).trim();
        let name = if name.is_empty() { bin } else { name };
        match apps.iter_mut().find(|a| a.key == bin) {
            // a playing stream's name wins; otherwise prefer the shortest client name ("discord" over "WEBRTC VoiceEngine")
            Some(a) if !a.playing && name.len() < a.label.len() => a.label = name.to_string(),
            Some(_) => {}
            None => apps.push(AppInfo { key: bin.to_string(), label: name.to_string(), playing: false }),
        }
    }
    apps.sort_by_key(|a| a.label.to_lowercase());
    apps
}

/// Make the links into `sink` match `selected`: link every output port of every selected
/// app's playback streams, remove links from apps that are no longer selected.
fn sync_app_links(dump: &[Value], selected: &[String], sink: &str) {
    let nodes: Vec<&Value> = dump.iter().filter(|o| obj_type(o) == "Node").collect();
    let bins = client_bins(dump);
    let Some(sink_id) = nodes
        .iter()
        .find(|n| n["info"]["props"]["node.name"].as_str() == Some(sink))
        .and_then(|n| n["id"].as_u64())
    else {
        return;
    };
    let ports: Vec<&Value> = dump.iter().filter(|o| obj_type(o) == "Port").collect();
    let port_node = |p: &Value| p["info"]["props"]["node.id"].as_u64();
    let channel = |p: &Value| p["info"]["props"]["audio.channel"].as_str().unwrap_or("").to_string();

    // sink inputs by channel (normally FL, FR)
    let sink_in: Vec<(String, u64)> = ports
        .iter()
        .filter(|p| port_node(p) == Some(sink_id) && p["info"]["direction"].as_str() == Some("input"))
        .filter_map(|p| Some((channel(p), p["id"].as_u64()?)))
        .collect();
    if sink_in.is_empty() {
        return;
    }
    let targets = |ch: &str| -> Vec<u64> {
        if let Some((_, id)) = sink_in.iter().find(|(c, _)| c == ch) {
            return vec![*id];
        }
        if ch == "LFE" {
            return vec![];
        }
        // surround → stereo: left-ish to FL, right-ish to FR, centre/mono to both
        let side = if ch.ends_with('L') { "FL" } else if ch.ends_with('R') { "FR" } else { "" };
        match sink_in.iter().find(|(c, _)| c == side) {
            Some((_, id)) => vec![*id],
            None => sink_in.iter().map(|(_, id)| *id).collect(),
        }
    };

    let mut want: Vec<(u64, u64)> = vec![];
    for n in &nodes {
        let Some(app) = stream_app(n, &bins) else { continue };
        if !selected.iter().any(|k| k.eq_ignore_ascii_case(&app.key) || k.eq_ignore_ascii_case(&app.label)) {
            continue;
        }
        let nid = n["id"].as_u64();
        for p in ports.iter().filter(|p| {
            port_node(p) == nid
                && p["info"]["direction"].as_str() == Some("output")
                && p["info"]["props"]["port.monitor"].as_bool() != Some(true)
        }) {
            if let Some(pid) = p["id"].as_u64() {
                want.extend(targets(&channel(p)).into_iter().map(|t| (pid, t)));
            }
        }
    }

    let have: Vec<(u64, u64, u64)> = dump
        .iter()
        .filter(|o| obj_type(o) == "Link" && o["info"]["input-node-id"].as_u64() == Some(sink_id))
        .filter_map(|l| Some((l["info"]["output-port-id"].as_u64()?, l["info"]["input-port-id"].as_u64()?, l["id"].as_u64()?)))
        .collect();
    for &(o, i, id) in &have {
        if !want.contains(&(o, i)) {
            let _ = Command::new("pw-link").args(["-d", &id.to_string()]).output();
        }
    }
    for &(o, i) in &want {
        if !have.iter().any(|&(ho, hi, _)| (ho, hi) == (o, i)) {
            let _ = Command::new("pw-link").args([o.to_string(), i.to_string()]).output();
        }
    }
}

/// Shared between the GUI and the background poller.
#[derive(Default)]
struct AppsState {
    apps: Vec<AppInfo>,         // apps playing right now
    selected: Vec<String>,      // keys of apps to send
    link_to: Option<String>,    // sink to link into while routing in only-apps mode
    available: Option<bool>,    // None until the first poll; false = no pw-dump (plain PulseAudio)
}

/// Every second: refresh the app list and, while routing, keep the links in sync
/// (apps open new streams all the time, e.g. browser tabs or a game restarting audio).
fn start_app_poller(state: Arc<Mutex<AppsState>>, ctx: egui::Context) {
    std::thread::spawn(move || loop {
        let (selected, link_to) = {
            let s = state.lock().unwrap();
            (s.selected.clone(), s.link_to.clone())
        };
        let dump = pw_dump();
        if let (Some(d), Some(sink)) = (&dump, &link_to) {
            sync_app_links(d, &selected, sink);
        }
        let apps = dump.as_deref().map(list_apps).unwrap_or_default();
        {
            let mut s = state.lock().unwrap();
            let changed = s.apps != apps || s.available != Some(dump.is_some());
            s.apps = apps;
            s.available = Some(dump.is_some());
            if changed {
                ctx.request_repaint();
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(1000));
    });
}

// ---------- routing ----------

struct Route {
    modules: Vec<u32>, // unloaded in reverse order
    sys_loop: u32,
    mic_loop: Option<u32>,
    prev_default_source: Option<String>,
    moved: Vec<String>, // names of apps moved onto the virtual mic (shown in the status line)
    listen_loop: Option<u32>,
    meter: Option<Meter>,
}

/// Live peak level of what the virtual mic is sending, read with a tiny `parec` capture.
struct Meter {
    child: Child,
    level: Arc<AtomicU32>, // f32 bits, 0.0..=1.0
}

impl Meter {
    fn start(ctx: egui::Context, device: &str) -> Option<Meter> {
        let mut child = Command::new("parec")
            .args([
                "-d", device, "--raw", "--format=s16le", "--channels=1", "--rate=16000",
                "--latency-msec=30", "--client-name=sys2mic-meter",
                "--property=media.role=Peak", "--property=media.name=sys2mic level meter",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let mut out = child.stdout.take()?;
        let level = Arc::new(AtomicU32::new(0));
        let lv = level.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 960]; // 30 ms of 16 kHz mono s16
            let mut shown = 0f32;
            while out.read_exact(&mut buf).is_ok() {
                let peak = buf
                    .chunks_exact(2)
                    .map(|b| (i16::from_le_bytes([b[0], b[1]]) as f32).abs() / 32768.0)
                    .fold(0f32, f32::max);
                // fast attack, slow fall so the bar is readable
                shown = if peak > shown { peak } else { shown * 0.85 + peak * 0.15 };
                lv.store(shown.to_bits(), Ordering::Relaxed);
                ctx.request_repaint();
            }
        });
        Some(Meter { child, level })
    }

    fn level(&self) -> f32 {
        f32::from_bits(self.level.load(Ordering::Relaxed))
    }
}

impl Drop for Meter {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Move every app's recording stream onto `target`, skipping our own loopbacks,
/// monitor captures (screen recorders etc.) and peak-meter streams. Returns app names.
fn move_app_streams(our_modules: &[u32], target: &str) -> Vec<String> {
    let sources = pactl_json("sources");
    let name_of = |idx: u64| {
        sources
            .iter()
            .find(|s| s["index"].as_u64() == Some(idx))
            .and_then(|s| s["name"].as_str())
            .unwrap_or("")
            .to_string()
    };
    let mut moved = vec![];
    for so in pactl_json("source-outputs") {
        let owner = so["owner_module"].as_str().and_then(|s| s.parse::<u32>().ok())
            .or_else(|| so["owner_module"].as_u64().map(|v| v as u32));
        if owner.is_some_and(|o| our_modules.contains(&o)) {
            continue;
        }
        let p = &so["properties"];
        if p["media.name"].as_str().is_some_and(|n| n.contains("System-to-Mic")) {
            continue; // the remap-source's own capture
        }
        if p["stream.monitor"].as_str() == Some("true")
            || p["media.role"].as_str() == Some("Peak")
            || p["application.name"].as_str().is_some_and(|n| n.contains(TAG))
        {
            continue;
        }
        let src = name_of(so["source"].as_u64().unwrap_or(u64::MAX));
        if src == target || src.ends_with(".monitor") || src.contains(TAG) && target == VMIC {
            continue;
        }
        if let Some(idx) = so["index"].as_u64() {
            if pactl(&["move-source-output", &idx.to_string(), target]).is_ok() {
                let app = p["application.name"].as_str()
                    .or(p["application.process.binary"].as_str())
                    .unwrap_or("app");
                moved.push(app.to_string());
            }
        }
    }
    moved
}

impl Route {
    fn start(cfg: &Config, keep: &[u32]) -> Result<Route, String> {
        cleanup_stale(keep);
        let mut r = Route {
            modules: vec![], sys_loop: 0, mic_loop: None, prev_default_source: None,
            moved: vec![], listen_loop: None, meter: None,
        };
        let res = (|| {
            r.modules.push(load_module(
                "module-null-sink",
                &[
                    format!("sink_name={MIX_SINK}"),
                    "sink_properties=device.description=Sys2Mic-Mix".into(),
                ],
            )?);
            r.modules.push(load_module(
                "module-remap-source",
                &[
                    format!("master={MIX_SINK}.monitor"),
                    format!("source_name={VMIC}"),
                    "source_properties=device.description=System-to-Mic".into(),
                ],
            )?);
            let loopback = |source: String| {
                load_module(
                    "module-loopback",
                    &[
                        format!("source={source}"),
                        format!("sink={MIX_SINK}"),
                        format!("latency_msec={}", cfg.latency_ms),
                        "source_dont_move=true".into(),
                        "sink_dont_move=true".into(),
                        format!("sink_input_properties=media.name={TAG}-loopback"),
                    ],
                )
            };
            let sys_source = if cfg.only_apps {
                r.modules.push(load_module(
                    "module-null-sink",
                    &[
                        format!("sink_name={APPS_SINK}"),
                        "sink_properties=device.description=Sys2Mic-Apps".into(),
                    ],
                )?);
                format!("{APPS_SINK}.monitor")
            } else {
                format!("{}.monitor", cfg.output)
            };
            r.sys_loop = loopback(sys_source)?;
            r.modules.push(r.sys_loop);
            if cfg.include_mic && !cfg.mic.is_empty() {
                let id = loopback(cfg.mic.clone())?;
                r.modules.push(id);
                r.mic_loop = Some(id);
            }
            if cfg.make_default {
                r.prev_default_source = pactl(&["get-default-source"]).ok();
                pactl(&["set-default-source", VMIC])?;
                // Apps already recording (e.g. a game with no mic picker) don't follow the
                // default change, so move their streams onto the virtual mic too.
                r.moved = move_app_streams(&r.modules, VMIC);
            }
            Ok::<(), String>(())
        })();
        match res {
            Ok(()) => {
                r.apply_volumes(cfg);
                Ok(r)
            }
            Err(e) => {
                r.stop();
                Err(e)
            }
        }
    }

    fn set_vol(module: u32, pct: f32) {
        // The sink-input appears a moment after the module loads; retry briefly.
        for _ in 0..20 {
            if let Some(idx) = sink_input_of_module(module) {
                let _ = pactl(&["set-sink-input-volume", &idx.to_string(), &format!("{}%", pct.round() as i32)]);
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }

    fn apply_volumes(&self, cfg: &Config) {
        Self::set_vol(self.sys_loop, if cfg.sys_muted { 0.0 } else { cfg.sys_vol });
        if let Some(m) = self.mic_loop {
            Self::set_vol(m, if cfg.mic_muted { 0.0 } else { cfg.mic_vol });
        }
        if let Some(m) = self.listen_loop {
            Self::set_vol(m, cfg.listen_vol);
        }
    }

    /// Play the virtual mic back on `cfg.listen_out` (after `cfg.listen_delay_ms`) so you can hear what's sent.
    fn set_listen(&mut self, on: bool, cfg: &Config) -> Result<(), String> {
        if let Some(id) = self.listen_loop.take() {
            self.modules.retain(|&m| m != id);
            let _ = pactl(&["unload-module", &id.to_string()]);
        }
        if on {
            let id = load_module(
                "module-loopback",
                &[
                    format!("source={VMIC}"),
                    format!("sink={}", cfg.listen_out),
                    format!("latency_msec={}", cfg.listen_delay_ms.max(5)),
                    "source_dont_move=true".into(),
                    "sink_dont_move=true".into(),
                    format!("sink_input_properties=media.name={TAG}-listen"),
                ],
            )?;
            self.modules.push(id);
            self.listen_loop = Some(id);
            Self::set_vol(id, cfg.listen_vol);
        }
        Ok(())
    }

    fn stop(&mut self) {
        self.meter = None;
        if let Some(prev) = self.prev_default_source.take() {
            if prev != VMIC {
                let _ = pactl(&["set-default-source", &prev]);
                // Put apps that are still recording from the virtual mic back on the real one
                // before it disappears (otherwise they'd fall back to whatever PipeWire picks).
                let _ = move_app_streams(&self.modules, &prev);
            }
        }
        self.moved.clear();
        self.listen_loop = None;
        for m in self.modules.drain(..).rev() {
            let _ = pactl(&["unload-module", &m.to_string()]);
        }
    }
}

impl Drop for Route {
    fn drop(&mut self) {
        self.stop();
    }
}

/// "Hear myself": the real mic played straight to an output with minimal delay (sidetone),
/// independent of the main routing. Also meters the mic, so you can see it picks you up.
struct HearSelf {
    module: u32,
    meter: Option<Meter>,
}

const HEAR_LATENCY_MS: u32 = 10;

impl HearSelf {
    fn start(cfg: &Config, ctx: egui::Context) -> Result<HearSelf, String> {
        let module = load_module(
            "module-loopback",
            &[
                format!("source={}", cfg.mic),
                format!("sink={}", cfg.hear_out),
                format!("latency_msec={HEAR_LATENCY_MS}"),
                "source_dont_move=true".into(),
                "sink_dont_move=true".into(),
                format!("sink_input_properties=media.name={TAG}-hear-myself"),
            ],
        )?;
        Route::set_vol(module, cfg.hear_vol);
        Ok(HearSelf { module, meter: Meter::start(ctx, &cfg.mic) })
    }

    fn level(&self) -> f32 {
        self.meter.as_ref().map_or(0.0, |m| m.level())
    }
}

impl Drop for HearSelf {
    fn drop(&mut self) {
        self.meter = None;
        let _ = pactl(&["unload-module", &self.module.to_string()]);
    }
}

// ---------- config ----------

#[derive(Clone)]
struct Config {
    output: String,
    only_apps: bool,   // send only the selected apps instead of the whole output
    apps: Vec<String>, // AppInfo keys
    known_apps: Vec<(String, String)>, // (key, label) of every app seen playing, so silent apps stay pickable
    mic: String,
    include_mic: bool,
    sys_vol: f32,
    mic_vol: f32,
    sys_muted: bool,
    mic_muted: bool,
    latency_ms: u32,
    make_default: bool,
    listen: bool, // not saved: always starts off, so it can't surprise you with feedback
    listen_out: String,
    listen_vol: f32,
    listen_delay_ms: u32,
    hear_out: String, // where "Hear myself" plays your mic (headphones)
    hear_vol: f32,
}

fn config_path() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config"));
    base.join("sys2mic/config.json")
}

impl Config {
    fn load() -> Config {
        let v: Value = fs::read_to_string(config_path())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or(Value::Null);
        let s = |k: &str, d: String| v[k].as_str().map(String::from).unwrap_or(d);
        let f = |k: &str, d: f32| v[k].as_f64().map(|x| x as f32).unwrap_or(d);
        let b = |k: &str, d: bool| v[k].as_bool().unwrap_or(d);
        Config {
            output: s("output", pactl(&["get-default-sink"]).unwrap_or_default()),
            only_apps: b("only_apps", false),
            apps: v["apps"]
                .as_array()
                .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
                .unwrap_or_default(),
            known_apps: v["known_apps"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|x| Some((x["key"].as_str()?.to_string(), x["label"].as_str()?.to_string())))
                        .collect()
                })
                .unwrap_or_default(),
            mic: s("mic", pactl(&["get-default-source"]).unwrap_or_default()),
            include_mic: b("include_mic", true),
            sys_vol: f("sys_vol", 50.0),
            mic_vol: f("mic_vol", 100.0),
            sys_muted: b("sys_muted", false),
            mic_muted: b("mic_muted", false),
            latency_ms: v["latency_ms"].as_u64().unwrap_or(30) as u32,
            make_default: b("make_default", false),
            listen: false,
            listen_out: s("listen_out", String::new()),
            listen_vol: f("listen_vol", 100.0),
            listen_delay_ms: v["listen_delay_ms"].as_u64().unwrap_or(300) as u32,
            hear_out: s("hear_out", pactl(&["get-default-sink"]).unwrap_or_default()),
            hear_vol: f("hear_vol", 30.0),
        }
    }

    fn save(&self) {
        let v = serde_json::json!({
            "output": self.output, "only_apps": self.only_apps, "apps": self.apps,
            "known_apps": self.known_apps.iter().map(|(k, l)| serde_json::json!({"key": k, "label": l})).collect::<Vec<_>>(),
            "mic": self.mic, "include_mic": self.include_mic,
            "sys_vol": self.sys_vol, "mic_vol": self.mic_vol,
            "sys_muted": self.sys_muted, "mic_muted": self.mic_muted,
            "latency_ms": self.latency_ms, "make_default": self.make_default,
            "listen_out": self.listen_out, "listen_vol": self.listen_vol,
            "listen_delay_ms": self.listen_delay_ms,
            "hear_out": self.hear_out, "hear_vol": self.hear_vol,
        });
        let p = config_path();
        if let Some(d) = p.parent() {
            let _ = fs::create_dir_all(d);
        }
        let _ = fs::write(p, serde_json::to_string_pretty(&v).unwrap());
    }
}

// ---------- GUI ----------

struct App {
    cfg: Config,
    outputs: Vec<Device>,
    mics: Vec<Device>,
    route: Option<Route>,
    hear: Option<HearSelf>, // not saved: always starts off
    status: String,
    ctx: egui::Context,
    apps: Arc<Mutex<AppsState>>,
    add_app: String, // text box for adding an app by name
}

impl App {
    fn new(ctx: egui::Context) -> App {
        theme::apply(&ctx);
        let cfg = Config::load();
        let apps = Arc::new(Mutex::new(AppsState { selected: cfg.apps.clone(), ..Default::default() }));
        start_app_poller(apps.clone(), ctx.clone());
        let mut app = App {
            cfg,
            outputs: vec![],
            mics: vec![],
            route: None,
            hear: None,
            status: "Stopped".into(),
            ctx,
            apps,
            add_app: String::new(),
        };
        app.refresh();
        if std::env::args().any(|a| a == "--start") {
            app.toggle();
        }
        app
    }

    fn refresh(&mut self) {
        self.outputs = list_outputs();
        self.mics = list_mics();
    }

    fn toggle(&mut self) {
        if let Some(mut r) = self.route.take() {
            self.apps.lock().unwrap().link_to = None;
            r.stop();
            self.cfg.listen = false;
            self.status = "Stopped".into();
        } else {
            let keep: Vec<u32> = self.hear.iter().map(|h| h.module).collect();
            match Route::start(&self.cfg, &keep) {
                Ok(mut r) => {
                    r.meter = Meter::start(self.ctx.clone(), VMIC);
                    if self.cfg.only_apps {
                        let mut a = self.apps.lock().unwrap();
                        a.selected = self.cfg.apps.clone();
                        a.link_to = Some(APPS_SINK.into());
                    }
                    self.status = if r.moved.is_empty() {
                        "Running — select \"System-to-Mic\" as the microphone in your app".into()
                    } else {
                        format!("Running — moved to System-to-Mic: {}", r.moved.join(", "))
                    };
                    self.route = Some(r);
                }
                Err(e) => self.status = format!("Error: {e}"),
            }
        }
    }

    /// Rows of apps to send: open apps first, then remembered / typed ones that aren't running.
    /// Can be changed while running; the poller applies it within a second.
    fn app_picker(&mut self, ui: &mut egui::Ui) -> bool {
        let (open, available) = {
            let a = self.apps.lock().unwrap();
            (a.apps.clone(), a.available)
        };
        if available == Some(false) {
            ui.colored_label(theme::RED, "Picking apps needs PipeWire (pw-dump / pw-link were not found).");
            return false;
        }
        let mut changed = false;
        for a in &open {
            match self.cfg.known_apps.iter_mut().find(|(k, _)| k == &a.key) {
                Some((_, l)) if a.playing && *l != a.label => {
                    *l = a.label.clone();
                    changed = true;
                }
                Some(_) => {}
                None => {
                    self.cfg.known_apps.push((a.key.clone(), a.label.clone()));
                    changed = true; // save it
                }
            }
        }
        let mut rows: Vec<(AppInfo, bool)> = open.into_iter().map(|a| (a, true)).collect();
        let mut closed: Vec<AppInfo> = self
            .cfg
            .known_apps
            .iter()
            .map(|(k, l)| AppInfo { key: k.clone(), label: l.clone(), playing: false })
            .chain(self.cfg.apps.iter().map(|k| AppInfo { key: k.clone(), label: k.clone(), playing: false }))
            .collect();
        closed.sort_by_key(|a| a.label.to_lowercase());
        for a in closed {
            if !rows.iter().any(|(r, _)| r.key.eq_ignore_ascii_case(&a.key)) {
                rows.push((a, false));
            }
        }

        let mut forget: Option<String> = None;
        if rows.is_empty() {
            ui.weak("No apps are connected to audio. Open one, or add it by name below.");
        }
        egui::Frame::none()
            .fill(ui.visuals().extreme_bg_color)
            .rounding(6.0)
            .inner_margin(egui::Margin::symmetric(8.0, 4.0))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                egui::ScrollArea::vertical().max_height(190.0).auto_shrink([false, true]).show(ui, |ui| {
                    for (app, is_open) in rows {
                        let mut on = self.cfg.apps.iter().any(|k| k.eq_ignore_ascii_case(&app.key));
                        ui.horizontal(|ui| {
                            ui.set_min_height(26.0);
                            let name = if is_open { egui::RichText::new(&app.label) } else { egui::RichText::new(&app.label).weak() };
                            let r = ui.checkbox(&mut on, name).on_hover_text(format!("program: {}", app.key));
                            if r.changed() {
                                if on {
                                    self.cfg.apps.push(app.key.clone());
                                } else {
                                    self.cfg.apps.retain(|k| !k.eq_ignore_ascii_case(&app.key));
                                }
                                changed = true;
                            }
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if !is_open && !on && ui.small_button("✕").on_hover_text("Forget this app").clicked() {
                                    forget = Some(app.key.clone());
                                }
                                if app.playing {
                                    theme::badge(ui, "playing", theme::GREEN);
                                } else if !is_open {
                                    theme::badge(ui, "not running", ui.visuals().weak_text_color());
                                }
                            });
                        });
                    }
                });
            });
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let r = ui.add(
                egui::TextEdit::singleline(&mut self.add_app)
                    .hint_text("Add an app by name, e.g. spotify")
                    .desired_width(ui.available_width() - 60.0),
            );
            let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let typed = self.add_app.trim().to_string();
            // use the real key if the name matches an app we've seen ("Google Chrome" → "chrome")
            let name = self
                .cfg
                .known_apps
                .iter()
                .find(|(k, l)| k.eq_ignore_ascii_case(&typed) || l.eq_ignore_ascii_case(&typed))
                .map(|(k, _)| k.clone())
                .unwrap_or(typed);
            if (ui.add_sized([52.0, 24.0], egui::Button::new("Add")).clicked() || enter) && !name.is_empty() {
                if !self.cfg.apps.iter().any(|k| k.eq_ignore_ascii_case(&name)) {
                    self.cfg.apps.push(name);
                    changed = true;
                }
                self.add_app.clear();
            }
        });
        if let Some(k) = forget {
            self.cfg.known_apps.retain(|(kk, _)| kk != &k);
            changed = true;
        }
        if changed {
            self.apps.lock().unwrap().selected = self.cfg.apps.clone();
        }
        changed
    }

    fn picker(ui: &mut egui::Ui, id: &str, list: &[Device], sel: &mut String, enabled: bool) -> bool {
        let label = list
            .iter()
            .find(|d| &d.name == sel)
            .map(|d| d.desc.clone())
            .unwrap_or_else(|| if sel.is_empty() { "choose…".into() } else { sel.clone() });
        let before = sel.clone();
        ui.add_enabled_ui(enabled, |ui| {
            egui::ComboBox::from_id_salt(id)
                .width(ui.available_width())
                .selected_text(label)
                .show_ui(ui, |ui| {
                    for d in list {
                        ui.selectable_value(sel, d.name.clone(), &d.desc);
                    }
                });
        });
        *sel != before
    }

    /// "Volume  [=====slider=====] 120%  [Mute]" on one line.
    fn volume_row(ui: &mut egui::Ui, label: &str, vol: &mut f32, muted: Option<&mut bool>, max: f32) -> bool {
        let mut changed = false;
        let mut no_mute = false;
        let has_mute = muted.is_some();
        let muted = muted.unwrap_or(&mut no_mute);
        ui.horizontal(|ui| {
            ui.add_sized([theme::LABEL_W, 20.0], egui::Label::new(label));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if has_mute {
                    let mute = egui::Button::new(if *muted { "🔇 Muted" } else { "🔊 Mute" }).selected(*muted);
                    if ui.add_sized([86.0, 22.0], mute).clicked() {
                        *muted = !*muted;
                        changed = true;
                    }
                }
                ui.spacing_mut().slider_width = (ui.available_width() - 70.0).max(80.0);
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    changed |= ui
                        .add_enabled(!*muted, egui::Slider::new(vol, 0.0..=max).suffix("%").step_by(1.0).trailing_fill(true))
                        .changed();
                });
            });
        });
        changed
    }
}

mod theme {
    use eframe::egui::{self, Color32};

    pub const GREEN: Color32 = Color32::from_rgb(70, 190, 110);
    pub const YELLOW: Color32 = Color32::from_rgb(225, 180, 50);
    pub const RED: Color32 = Color32::from_rgb(230, 85, 85);
    pub const ACCENT: Color32 = Color32::from_rgb(90, 140, 240);
    pub const LABEL_W: f32 = 80.0;

    pub fn apply(ctx: &egui::Context) {
        ctx.style_mut(|s| {
            use egui::{FontId, TextStyle};
            s.text_styles.insert(TextStyle::Body, FontId::proportional(14.5));
            s.text_styles.insert(TextStyle::Button, FontId::proportional(14.5));
            s.text_styles.insert(TextStyle::Small, FontId::proportional(12.0));
            s.text_styles.insert(TextStyle::Heading, FontId::proportional(20.0));
            s.spacing.item_spacing = egui::vec2(8.0, 8.0);
            s.spacing.button_padding = egui::vec2(10.0, 4.0);
            s.spacing.interact_size.y = 24.0;
            s.visuals.selection.bg_fill = ACCENT;
            s.visuals.widgets.inactive.rounding = 6.0.into();
            s.visuals.widgets.hovered.rounding = 6.0.into();
            s.visuals.widgets.active.rounding = 6.0.into();
        });
    }

    /// A titled, rounded panel.
    pub fn card<R>(ui: &mut egui::Ui, title: &str, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
        egui::Frame::none()
            .fill(ui.visuals().faint_bg_color)
            .stroke(ui.visuals().widgets.noninteractive.bg_stroke)
            .rounding(10.0)
            .inner_margin(14.0)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(egui::RichText::new(title).strong().size(15.5));
                ui.add_space(2.0);
                add(ui)
            })
            .inner
    }

    pub fn badge(ui: &mut egui::Ui, text: &str, color: Color32) {
        egui::Frame::none()
            .stroke(egui::Stroke::new(1.0_f32, color))
            .rounding(8.0)
            .inner_margin(egui::Margin::symmetric(6.0, 1.0))
            .show(ui, |ui| ui.label(egui::RichText::new(text).small().color(color)));
    }

    /// Horizontal level bar, -60..0 dB.
    pub fn meter(ui: &mut egui::Ui, level: f32, running: bool) {
        let db = 20.0 * level.max(1e-6).log10();
        let frac = if running { ((db + 60.0) / 60.0).clamp(0.0, 1.0) } else { 0.0 };
        let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 22.0), egui::Sense::hover());
        let p = ui.painter();
        p.rect_filled(rect, 6.0, ui.visuals().extreme_bg_color);
        let color = if level > 0.97 { RED } else if db > -12.0 { YELLOW } else { GREEN };
        if frac > 0.0 {
            let mut fill = rect;
            fill.set_width(rect.width() * frac);
            p.rect_filled(fill, 6.0, color);
        }
        let text = if !running {
            "not running".to_string()
        } else if db < -59.0 {
            "silence".to_string()
        } else {
            format!("{db:.0} dB")
        };
        p.text(rect.center(), egui::Align2::CENTER_CENTER, text, egui::FontId::proportional(12.5), ui.visuals().strong_text_color());
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let running = self.route.is_some();
        let mut vol_changed = false;
        let mut cfg_changed = false;
        let mut listen_toggled: Option<bool> = None;
        let mut delay_changed = false;
        let mut hear_toggled: Option<bool> = None;
        let mut hear_vol_changed = false;
        let mut toggle = false;

        egui::CentralPanel::default()
            .frame(egui::Frame::central_panel(&ctx.style()).inner_margin(16.0))
            .show(ctx, |ui| {
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            // ---- header: title, state, start/stop ----
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.heading("Sys2Mic");
                    let (dot, color) = if self.status.starts_with("Error") {
                        ("● Error", theme::RED)
                    } else if running {
                        ("● Sending to System-to-Mic", theme::GREEN)
                    } else {
                        ("○ Stopped", ui.visuals().weak_text_color())
                    };
                    ui.label(egui::RichText::new(dot).color(color));
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let (text, fill) = if running {
                        ("■  Stop", theme::RED.linear_multiply(0.8))
                    } else {
                        ("▶  Start", theme::GREEN.linear_multiply(0.8))
                    };
                    let btn = egui::Button::new(egui::RichText::new(text).size(16.0).strong().color(egui::Color32::WHITE))
                        .fill(fill)
                        .rounding(8.0);
                    if ui.add_sized([120.0, 40.0], btn).clicked() {
                        toggle = true;
                    }
                });
            });
            let lvl = self.route.as_ref().and_then(|r| r.meter.as_ref()).map_or(0.0, |m| m.level());
            theme::meter(ui, lvl, running);
            if self.status.starts_with("Error") || self.status.contains("moved") {
                let c = if self.status.starts_with("Error") { theme::RED } else { ui.visuals().weak_text_color() };
                ui.label(egui::RichText::new(&self.status).small().color(c));
            } else if running {
                ui.label(egui::RichText::new("Pick \"System-to-Mic\" as the microphone in your app.").small().weak());
            }
            ui.add_space(6.0);

            // ---- what gets sent ----
            theme::card(ui, "What goes into the mic", |ui| {
                ui.add_enabled_ui(!running, |ui| {
                    ui.horizontal(|ui| {
                        let w = (ui.available_width() - 8.0) / 2.0;
                        for (val, text) in [(true, "Selected apps"), (false, "All system audio")] {
                            let b = egui::Button::new(text).selected(self.cfg.only_apps == val);
                            if ui.add_sized([w, 28.0], b).clicked() && self.cfg.only_apps != val {
                                self.cfg.only_apps = val;
                                cfg_changed = true;
                            }
                        }
                    });
                });
                if self.cfg.only_apps {
                    ui.label(egui::RichText::new("Ticked apps go into the mic whenever they make sound, and still play on your speakers.").small().weak());
                    cfg_changed |= self.app_picker(ui);
                } else {
                    ui.horizontal(|ui| {
                        ui.add_sized([theme::LABEL_W, 20.0], egui::Label::new("From"));
                        cfg_changed |= Self::picker(ui, "out", &self.outputs, &mut self.cfg.output, !running);
                    });
                }
                vol_changed |= Self::volume_row(ui, "Volume", &mut self.cfg.sys_vol, Some(&mut self.cfg.sys_muted), 200.0);
            });
            ui.add_space(6.0);

            // ---- your microphone ----
            theme::card(ui, "Your microphone", |ui| {
                let hearing = self.hear.is_some();
                ui.horizontal(|ui| {
                    ui.add_sized([theme::LABEL_W, 20.0], egui::Label::new("Device"));
                    cfg_changed |= Self::picker(ui, "mic", &self.mics, &mut self.cfg.mic, !running && !hearing);
                });
                ui.add_enabled_ui(!running, |ui| {
                    cfg_changed |= ui.checkbox(&mut self.cfg.include_mic, "Mix my real mic in too").changed();
                });
                if self.cfg.include_mic {
                    vol_changed |= Self::volume_row(ui, "Volume", &mut self.cfg.mic_vol, Some(&mut self.cfg.mic_muted), 200.0);
                }

                // ---- hear myself ----
                ui.separator();
                ui.horizontal(|ui| {
                    let mut want = hearing;
                    ui.add_enabled_ui(!self.cfg.mic.is_empty() && !self.cfg.hear_out.is_empty(), |ui| {
                        if ui.checkbox(&mut want, "🎧 Hear myself on").on_hover_text("Plays your mic in your headphones with almost no delay, so you can hear yourself talk.").changed() {
                            hear_toggled = Some(want);
                        }
                    });
                    cfg_changed |= Self::picker(ui, "hear_out", &self.outputs, &mut self.cfg.hear_out, !hearing);
                });
                if hearing {
                    let lvl = self.hear.as_ref().map_or(0.0, |h| h.level());
                    theme::meter(ui, lvl, true);
                    ui.label(egui::RichText::new("The bar moves when you talk. If it stays on \"silence\", pick another device.").small().weak());
                    hear_vol_changed |= Self::volume_row(ui, "Hear vol", &mut self.cfg.hear_vol, None, 150.0);
                }
                ui.label(egui::RichText::new("Use headphones: on speakers your mic hears itself and screeches.").small().weak());
            });
            ui.add_space(6.0);

            // ---- listen ----
            // In only-apps mode nothing is taken from an output's monitor, so any output is safe.
            let conflict = !self.cfg.only_apps && !self.cfg.listen_out.is_empty() && self.cfg.listen_out == self.cfg.output;
            egui::CollapsingHeader::new(egui::RichText::new("🎧  Listen to what's being sent").strong())
                .default_open(self.cfg.listen)
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let mut want = self.cfg.listen;
                        ui.add_enabled_ui(running && !conflict && !self.cfg.listen_out.is_empty(), |ui| {
                            if ui.checkbox(&mut want, "Play it on").changed() {
                                listen_toggled = Some(want);
                            }
                        });
                        cfg_changed |= Self::picker(ui, "listen_out", &self.outputs, &mut self.cfg.listen_out, !self.cfg.listen);
                    });
                    if !running {
                        ui.label(egui::RichText::new("Start first, then turn this on.").small().weak());
                    }
                    if conflict {
                        ui.colored_label(theme::YELLOW, "⚠ Use a different output (e.g. headphones). The same one would feed back and screech.");
                    }
                    vol_changed |= Self::volume_row(ui, "Volume", &mut self.cfg.listen_vol, None, 150.0);
                    ui.horizontal(|ui| {
                        ui.add_sized([theme::LABEL_W, 20.0], egui::Label::new("Delay"));
                        ui.spacing_mut().slider_width = (ui.available_width() - 80.0).max(80.0);
                        let r = ui.add(egui::Slider::new(&mut self.cfg.listen_delay_ms, 0..=2000).suffix(" ms").step_by(10.0));
                        if r.drag_stopped() || (r.changed() && !r.dragged()) {
                            delay_changed = true;
                        }
                    });
                });

            // ---- advanced ----
            egui::CollapsingHeader::new(egui::RichText::new("⚙  Advanced").strong())
                .default_open(false)
                .show(ui, |ui| {
                    ui.add_enabled_ui(!running, |ui| {
                        cfg_changed |= ui
                            .checkbox(&mut self.cfg.make_default, "Make System-to-Mic the default mic while running")
                            .changed();
                        ui.label(egui::RichText::new("Needed for games like CS2 that have no microphone picker.").small().weak());
                        ui.horizontal(|ui| {
                            ui.add_sized([theme::LABEL_W, 20.0], egui::Label::new("Latency"));
                            cfg_changed |= ui.add(egui::Slider::new(&mut self.cfg.latency_ms, 5..=200).suffix(" ms")).changed();
                        });
                        if ui.button("⟳  Refresh device lists").clicked() {
                            self.refresh();
                        }
                    });
                    ui.label(
                        egui::RichText::new("Tip: if people in a call hear themselves, play the call through a different output than the one you forward.")
                            .small()
                            .weak(),
                    );
                });
            });
        });

        if toggle {
            self.cfg.save();
            self.toggle();
        }
        if delay_changed && self.cfg.listen {
            listen_toggled = Some(true); // reload the listen loopback with the new delay
            cfg_changed = true;
        }
        if let (Some(on), Some(r)) = (listen_toggled, self.route.as_mut()) {
            match r.set_listen(on, &self.cfg) {
                Ok(()) => self.cfg.listen = on,
                Err(e) => {
                    self.cfg.listen = false;
                    self.status = format!("Error: {e}");
                }
            }
        }
        if let Some(on) = hear_toggled {
            self.hear = None; // unloads the old loopback
            if on {
                match HearSelf::start(&self.cfg, self.ctx.clone()) {
                    Ok(h) => self.hear = Some(h),
                    Err(e) => self.status = format!("Error: {e}"),
                }
            }
        }
        if hear_vol_changed {
            if let Some(h) = &self.hear {
                Route::set_vol(h.module, self.cfg.hear_vol);
            }
            cfg_changed = true;
        }
        if vol_changed {
            if let Some(r) = &self.route {
                r.apply_volumes(&self.cfg);
            }
        }
        if vol_changed || cfg_changed {
            self.cfg.save();
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.cfg.save();
        self.hear = None;
        if let Some(mut r) = self.route.take() {
            self.apps.lock().unwrap().link_to = None;
            r.stop();
        }
    }
}

fn main() -> eframe::Result<()> {
    if std::env::args().any(|a| a == "--cleanup") {
        cleanup_stale(&[]);
        return Ok(());
    }
    if Command::new("pactl").arg("info").output().map(|o| !o.status.success()).unwrap_or(true) {
        eprintln!("sys2mic needs `pactl` and a running PipeWire (pipewire-pulse) or PulseAudio server.");
        std::process::exit(1);
    }
    // Single instance: hold an abstract unix socket for the life of the process (the kernel frees it
    // on exit, even after a crash). If it's taken, poke the running instance to raise its window and quit.
    let Some(instance) = single_instance() else {
        return Ok(());
    };
    let opts = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([560.0, 720.0])
            .with_min_inner_size([440.0, 420.0])
            .with_app_id("sys2mic")
            .with_title("Sys2Mic"),
        ..Default::default()
    };
    eframe::run_native("Sys2Mic", opts, Box::new(move |cc| {
        let ctx = cc.egui_ctx.clone();
        std::thread::spawn(move || {
            for _ in instance.incoming().flatten() {
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                ctx.request_repaint();
            }
        });
        Ok(Box::new(App::new(cc.egui_ctx.clone())))
    }))
}

/// Returns the listener if this is the first instance; `None` if another one is already running.
fn single_instance() -> Option<std::os::unix::net::UnixListener> {
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::{fs::MetadataExt, net::{SocketAddr, UnixListener, UnixStream}};
    let uid = fs::metadata("/proc/self").map(|m| m.uid()).unwrap_or(0);
    let addr = SocketAddr::from_abstract_name(format!("sys2mic-{uid}")).ok()?;
    match UnixListener::bind_addr(&addr) {
        Ok(l) => Some(l),
        Err(_) => {
            let _ = UnixStream::connect_addr(&addr);
            eprintln!("sys2mic is already running.");
            None
        }
    }
}
