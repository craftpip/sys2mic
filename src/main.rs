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
    capture_to: Option<String>, // while running with "move recording apps": keep new recording streams on this source
    available: Option<bool>,    // None until the first poll; false = no pw-dump (plain PulseAudio)
}

/// Every 3 s (pw-dump is ~400 KB of JSON; every second cost ~5% CPU): refresh the app list and, while routing, keep the links in sync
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
            // Checked and done under the lock, so once stop clears capture_to no move can follow it.
            if let Some(t) = &s.capture_to {
                move_app_streams(t, None);
            }
            let changed = s.apps != apps || s.available != Some(dump.is_some());
            s.apps = apps;
            s.available = Some(dump.is_some());
            if changed {
                ctx.request_repaint();
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(3000));
    });
}

// ---------- routing ----------

struct Route {
    modules: Vec<u32>, // unloaded in reverse order
    sys_loop: u32,
    mic_loop: Option<u32>,
    return_to: Option<String>, // real mic to give moved apps back on stop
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
            let mut n = 0u32;
            while out.read_exact(&mut buf).is_ok() {
                let peak = buf
                    .chunks_exact(2)
                    .map(|b| (i16::from_le_bytes([b[0], b[1]]) as f32).abs() / 32768.0)
                    .fold(0f32, f32::max);
                // fast attack, slow fall so the bar is readable
                shown = if peak > shown { peak } else { shown * 0.85 + peak * 0.15 };
                lv.store(shown.to_bits(), Ordering::Relaxed);
                // Redraw ~8 times a second, not on every 30 ms chunk: a redraw per chunk costs a
                // constant ~8% of a CPU core while running, which games feel.
                n += 1;
                // ...and not at all while the window is minimized.
                if n % 4 == 0 && ctx.input(|i| i.viewport().minimized) != Some(true) {
                    ctx.request_repaint();
                }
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

/// Move apps' recording streams onto `target` (only those on `only_from`, if given), skipping
/// streams owned by a module (our loopbacks and other audio plumbing), monitor captures
/// (screen recorders etc.) and peak-meter streams. Returns app names.
fn move_app_streams(target: &str, only_from: Option<&str>) -> Vec<String> {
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
        if owner.is_some() {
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
        if only_from.is_some_and(|f| f != src) {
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
            modules: vec![], sys_loop: 0, mic_loop: None, return_to: None,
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
                // Move recording apps (e.g. a game with no mic picker) onto the virtual mic; the
                // poller moves ones that start later. The system default mic is never changed: that
                // setting is saved by the session manager, and a run that didn't stop cleanly left
                // every app on a mic that no longer existed.
                r.return_to = if cfg.mic.is_empty() { pactl(&["get-default-source"]).ok() } else { Some(cfg.mic.clone()) };
                r.moved = move_app_streams(VMIC, None);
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
        // Give apps on the virtual mic the real one back before it disappears.
        if let Some(mic) = self.return_to.take().filter(|m| !m.contains(TAG)) {
            move_app_streams(&mic, Some(VMIC));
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

/// Undo what a run that didn't stop cleanly (crash, kill, older version) left behind: apps still
/// on the virtual mic go back to the real one, our modules are unloaded, and a system default mic
/// that an older version set to the virtual mic is pointed back at the real one.
fn recover(mic: &str) {
    if !mic.is_empty() {
        move_app_streams(mic, Some(VMIC));
    }
    cleanup_stale(&[]);
    let configured = Command::new("pw-metadata")
        .args(["0", "default.configured.audio.source"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    if !mic.is_empty() && configured.contains(&format!("\"{VMIC}\"")) {
        let _ = pactl(&["set-default-source", mic]);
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
        recover(&cfg.mic);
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
            {
                let mut a = self.apps.lock().unwrap();
                a.link_to = None;
                a.capture_to = None;
            }
            r.stop();
            self.cfg.listen = false;
            self.status = "Stopped".into();
        } else {
            let keep: Vec<u32> = self.hear.iter().map(|h| h.module).collect();
            match Route::start(&self.cfg, &keep) {
                Ok(mut r) => {
                    r.meter = Meter::start(self.ctx.clone(), VMIC);
                    if self.cfg.make_default {
                        self.apps.lock().unwrap().capture_to = Some(VMIC.into());
                    }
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
    /// Can be changed while running; the poller applies it within a few seconds.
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
        // Ticked apps first, so what is being sent is always in view.
        rows.sort_by_key(|(a, _)| !self.cfg.apps.iter().any(|k| k.eq_ignore_ascii_case(&a.key)));

        let mut forget: Option<String> = None;
        egui::ScrollArea::vertical().max_height(168.0).auto_shrink([false, true]).show(ui, |ui| {
            if rows.is_empty() {
                ui.weak("No apps are using audio yet.");
            }
            for (app, is_open) in rows {
                let mut on = self.cfg.apps.iter().any(|k| k.eq_ignore_ascii_case(&app.key));
                ui.horizontal(|ui| {
                    ui.set_min_height(24.0);
                    let name = if is_open { egui::RichText::new(&app.label) } else { egui::RichText::new(&app.label).weak() };
                    if ui.checkbox(&mut on, name).on_hover_text(format!("program: {}", app.key)).changed() {
                        if on {
                            self.cfg.apps.push(app.key.clone());
                        } else {
                            self.cfg.apps.retain(|k| !k.eq_ignore_ascii_case(&app.key));
                        }
                        changed = true;
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if !is_open && !on {
                            let x = egui::Button::new(egui::RichText::new("×").weak()).frame(false);
                            if ui.add(x).on_hover_text("Forget this app").clicked() {
                                forget = Some(app.key.clone());
                            }
                        }
                        if app.playing {
                            theme::dot(ui, theme::GREEN).on_hover_text("playing");
                        }
                    });
                });
            }
        });
        let r = ui.add(
            egui::TextEdit::singleline(&mut self.add_app)
                .hint_text("+ Add an app by name, then Enter")
                .frame(false)
                .desired_width(ui.available_width()),
        );
        if r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
            let typed = self.add_app.trim().to_string();
            // use the real key if the name matches an app we've seen ("Google Chrome" → "chrome")
            let name = self
                .cfg
                .known_apps
                .iter()
                .find(|(k, l)| k.eq_ignore_ascii_case(&typed) || l.eq_ignore_ascii_case(&typed))
                .map(|(k, _)| k.clone())
                .unwrap_or(typed);
            if !name.is_empty() && !self.cfg.apps.iter().any(|k| k.eq_ignore_ascii_case(&name)) {
                self.cfg.apps.push(name);
                changed = true;
            }
            self.add_app.clear();
        }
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
            .unwrap_or_else(|| if sel.is_empty() { "Choose…".into() } else { sel.clone() });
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

    /// "Label  [======slider======] 72%  🔊" on one line; the speaker icon mutes.
    fn volume_row(ui: &mut egui::Ui, label: &str, vol: &mut f32, muted: Option<&mut bool>, max: f32) -> bool {
        let mut changed = false;
        ui.horizontal(|ui| {
            ui.add_sized([theme::LABEL_W, 20.0], egui::Label::new(egui::RichText::new(label).weak()));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let is_muted = match muted {
                    Some(m) => {
                        let icon = egui::Button::new(if *m { "🔇" } else { "🔊" }).frame(false);
                        if ui.add_sized([22.0, 20.0], icon).on_hover_text(if *m { "Unmute" } else { "Mute" }).clicked() {
                            *m = !*m;
                            changed = true;
                        }
                        *m
                    }
                    None => false,
                };
                ui.add_sized([44.0, 20.0], egui::Label::new(egui::RichText::new(if is_muted { "muted".into() } else { format!("{:.0}%", vol) }).weak()));
                ui.spacing_mut().slider_width = ui.available_width().max(60.0);
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    let r = ui.add_enabled(!is_muted, egui::Slider::new(vol, 0.0..=max).show_value(false).step_by(1.0).trailing_fill(true));
                    changed |= r.changed();
                    // Mouse wheel over the slider changes the volume (2% per notch) instead of scrolling the page.
                    if r.hovered() && !is_muted {
                        let dy = ui.input(|i| i.raw_scroll_delta.y);
                        if dy != 0.0 {
                            let step = if dy.abs() >= 20.0 { 2.0 * dy.signum() } else { dy * 0.1 }; // wheel notch vs touchpad
                            *vol = (*vol + step).clamp(0.0, max);
                            changed = true;
                            ui.input_mut(|i| {
                                i.raw_scroll_delta = egui::Vec2::ZERO;
                                i.smooth_scroll_delta = egui::Vec2::ZERO;
                            });
                        }
                    }
                });
            });
        });
        changed
    }
}

mod theme {
    use eframe::egui::{self, Color32};

    pub const GREEN: Color32 = Color32::from_rgb(80, 200, 120);
    pub const YELLOW: Color32 = Color32::from_rgb(225, 180, 50);
    pub const RED: Color32 = Color32::from_rgb(235, 90, 90);
    pub const ACCENT: Color32 = Color32::from_rgb(110, 150, 245);
    pub const LABEL_W: f32 = 72.0;
    const BG: Color32 = Color32::from_rgb(22, 22, 25);
    const FIELD: Color32 = Color32::from_rgb(34, 34, 39);
    const HOVER: Color32 = Color32::from_rgb(44, 44, 50);

    pub fn apply(ctx: &egui::Context) {
        ctx.set_visuals(egui::Visuals::dark());
        ctx.style_mut(|s| {
            use egui::{FontId, TextStyle};
            s.text_styles.insert(TextStyle::Body, FontId::proportional(14.0));
            s.text_styles.insert(TextStyle::Button, FontId::proportional(14.0));
            s.text_styles.insert(TextStyle::Small, FontId::proportional(11.5));
            s.text_styles.insert(TextStyle::Heading, FontId::proportional(19.0));
            s.spacing.item_spacing = egui::vec2(8.0, 7.0);
            s.spacing.button_padding = egui::vec2(10.0, 5.0);
            s.spacing.interact_size.y = 26.0;
            s.spacing.scroll = egui::style::ScrollStyle::solid();
            s.spacing.scroll.bar_width = 6.0;
            let v = &mut s.visuals;
            v.panel_fill = BG;
            v.window_fill = FIELD;
            v.extreme_bg_color = FIELD;
            v.faint_bg_color = FIELD;
            v.selection.bg_fill = ACCENT;
            v.selection.stroke.color = Color32::WHITE;
            v.slider_trailing_fill = true;
            for w in [&mut v.widgets.inactive, &mut v.widgets.hovered, &mut v.widgets.active, &mut v.widgets.open] {
                w.rounding = 7.0.into();
                w.bg_stroke = egui::Stroke::NONE;
            }
            v.widgets.inactive.bg_fill = FIELD;
            v.widgets.inactive.weak_bg_fill = FIELD;
            v.widgets.hovered.bg_fill = HOVER;
            v.widgets.hovered.weak_bg_fill = HOVER;
            v.widgets.active.weak_bg_fill = HOVER;
            v.widgets.open.weak_bg_fill = HOVER;
            v.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0_f32, Color32::from_gray(40));
        });
    }

    /// A quiet section heading: small, uppercase, dim.
    pub fn section(ui: &mut egui::Ui, title: &str) {
        ui.add_space(14.0);
        ui.label(egui::RichText::new(title.to_uppercase()).small().strong().color(ui.visuals().weak_text_color()));
        ui.add_space(2.0);
    }

    pub fn dot(ui: &mut egui::Ui, color: Color32) -> egui::Response {
        let (rect, resp) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
        ui.painter().circle_filled(rect.center(), 3.5, color);
        resp
    }

    /// An on/off switch.
    pub fn switch(ui: &mut egui::Ui, on: &mut bool) -> egui::Response {
        let (rect, mut resp) = ui.allocate_exact_size(egui::vec2(36.0, 20.0), egui::Sense::click());
        if resp.clicked() {
            *on = !*on;
            resp.mark_changed();
        }
        let t = ui.ctx().animate_bool(resp.id, *on);
        let enabled = ui.is_enabled();
        let off_fill = if resp.hovered() && enabled { HOVER } else { FIELD };
        let fill = if enabled { lerp(off_fill, ACCENT, t) } else { off_fill.gamma_multiply(0.6) };
        let p = ui.painter();
        p.rect_filled(rect, 10.0, fill);
        let x = egui::lerp(rect.left() + 10.0..=rect.right() - 10.0, t);
        let knob = if enabled { Color32::WHITE } else { Color32::from_gray(110) };
        p.circle_filled(egui::pos2(x, rect.center().y), 7.0, knob);
        resp
    }

    fn lerp(a: Color32, b: Color32, t: f32) -> Color32 {
        let m = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t) as u8;
        Color32::from_rgb(m(a.r(), b.r()), m(a.g(), b.g()), m(a.b(), b.b()))
    }

    /// "Label ............ [switch]". Returns true when flipped.
    pub fn switch_row(ui: &mut egui::Ui, label: &str, on: &mut bool, enabled: bool, hint: &str) -> bool {
        let mut changed = false;
        ui.horizontal(|ui| {
            ui.set_min_height(26.0);
            ui.add_enabled(enabled, egui::Label::new(label));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add_enabled_ui(enabled, |ui| {
                    changed = switch(ui, on).on_hover_text(hint).changed();
                });
            });
        });
        changed
    }

    /// Two-way choice drawn as one control.
    pub fn segmented(ui: &mut egui::Ui, value: &mut bool, a: (bool, &str), b: (bool, &str)) -> bool {
        let mut changed = false;
        egui::Frame::none().fill(FIELD).rounding(8.0).inner_margin(3.0).show(ui, |ui| {
            ui.spacing_mut().item_spacing.x = 3.0;
            ui.horizontal(|ui| {
                let w = (ui.available_width() - 3.0) / 2.0;
                for (val, text) in [a, b] {
                    let sel = *value == val;
                    let txt = egui::RichText::new(text).color(if sel { Color32::WHITE } else { ui.visuals().weak_text_color() });
                    let btn = egui::Button::new(txt).fill(if sel { HOVER } else { Color32::TRANSPARENT }).rounding(6.0);
                    if ui.add_sized([w, 26.0], btn).clicked() && !sel {
                        *value = val;
                        changed = true;
                    }
                }
            });
        });
        changed
    }

    /// What the flow diagram shows.
    pub struct Flow<'a> {
        pub running: bool,
        pub apps: &'a str,     // left-top node label
        pub apps_on: bool,     // apps are being sent (running, not muted)
        pub voice_on: bool,    // real mic mixed in (running, not muted)
        pub game: &'a str,     // right node label
        pub hear_on: bool,     // "Hear myself": mic → headphones
        pub listen_on: bool,   // "Listen to what's sent": System-to-Mic → headphones
        pub level: f32,        // what System-to-Mic is sending, 0..1
    }

    /// Animated diagram of where the sound goes. Dots move along a line only while sound is
    /// sent that way; lines that carry nothing are dim. Animates while visible; stops when minimized.
    pub fn flow(ui: &mut egui::Ui, f: &Flow) {
        let w = ui.available_width();
        let (rect, _) = ui.allocate_exact_size(egui::vec2(w, 132.0), egui::Sense::hover());
        let p = ui.painter_at(rect);
        let rect = rect.shrink2(egui::vec2(3.0, 0.0)); // keep box borders inside the clip
        let w = rect.width();
        let time = ui.input(|i| i.time) as f32;
        let weak = ui.visuals().weak_text_color();
        let strong = ui.visuals().strong_text_color();
        let at = |x: f32, y: f32| rect.min + egui::vec2(x, y);

        // three columns with room for the lines between them, at any window width
        let node_w = (w * 0.25).min(120.0);
        let mid_w = (w * 0.30).min(130.0);
        let apps = egui::Rect::from_min_size(at(0.0, 4.0), egui::vec2(node_w, 34.0));
        let voice = egui::Rect::from_min_size(at(0.0, 56.0), egui::vec2(node_w, 34.0));
        let vmic = egui::Rect::from_center_size(at(w * 0.52, 47.0), egui::vec2(mid_w, 40.0));
        let game = egui::Rect::from_min_size(at(w - node_w, 30.0), egui::vec2(node_w, 34.0));
        let phones = egui::Rect::from_min_size(at(w - node_w, 94.0), egui::vec2(node_w, 34.0));

        // Steady, calm pace (px per second). Loudness makes the dots bigger, not faster: changing the
        // speed with the level made every dot jump.
        const PX_PER_SEC: f32 = 22.0;
        let radius = 2.5 + f.level.clamp(0.0, 1.0) * 1.5;
        let edge = |a: egui::Pos2, b: egui::Pos2, on: bool, color: Color32, phase: f32| {
            let dx = (b.x - a.x) * 0.5;
            let pts = [a, a + egui::vec2(dx, 0.0), b - egui::vec2(dx, 0.0), b];
            let line = if on { color.gamma_multiply(0.45) } else { Color32::from_gray(48) };
            p.add(egui::epaint::CubicBezierShape::from_points_stroke(pts, false, Color32::TRANSPARENT, egui::Stroke::new(2.0_f32, line)));
            if on {
                let curve = egui::epaint::CubicBezierShape::from_points_stroke(pts, false, Color32::TRANSPARENT, egui::Stroke::NONE);
                // one dot per ~28 px of line, moving at the same pace on every line
                let n = ((b - a).length() / 28.0).ceil().max(1.0) as usize;
                for k in 0..n {
                    let t = (time * PX_PER_SEC / (b - a).length().max(1.0) + phase + k as f32 / n as f32).fract();
                    let fade = (t * std::f32::consts::PI).sin(); // fade in and out at the ends
                    p.circle_filled(curve.sample(t), radius, color.gamma_multiply(0.35 + 0.65 * fade));
                }
            }
        };
        edge(apps.right_center(), vmic.left_center() - egui::vec2(0.0, 6.0), f.apps_on, GREEN, 0.0);
        edge(voice.right_center(), vmic.left_center() + egui::vec2(0.0, 6.0), f.voice_on, ACCENT, 0.13);
        edge(vmic.right_center(), game.left_center(), f.running, GREEN, 0.31);
        edge(voice.right_center() + egui::vec2(0.0, 8.0), phones.left_center() + egui::vec2(0.0, 6.0), f.hear_on, ACCENT, 0.57);
        edge(vmic.center_bottom(), phones.left_center() - egui::vec2(0.0, 6.0), f.listen_on, YELLOW, 0.71);

        let node = |r: egui::Rect, label: &str, on: bool, hero: bool| {
            let fill = if hero && on { ACCENT.gamma_multiply(0.22) } else { FIELD };
            let stroke = if on { egui::Stroke::new(1.0_f32, if hero { ACCENT } else { Color32::from_gray(80) }) } else { egui::Stroke::NONE };
            p.rect(r, 9.0, fill, stroke);
            let galley = p.layout(label.to_string(), egui::FontId::proportional(12.5), if on { strong } else { weak }, r.width() - 12.0);
            p.galley(r.center() - galley.size() / 2.0, galley, strong);
        };
        node(apps, f.apps, f.apps_on, false);
        node(voice, "Your voice", f.voice_on || f.hear_on, false);
        node(vmic, "System-to-Mic", f.running, true);
        node(game, f.game, f.running, false);
        node(phones, "Headphones", f.hear_on || f.listen_on, false);

        let moving = f.running || f.hear_on;
        // Smooth while in front, lighter while visible behind other windows, stopped when minimized.
        let (focused, minimized) = ui.input(|i| (i.focused, i.viewport().minimized == Some(true)));
        if moving && !minimized {
            let ms = if focused { 33 } else { 80 };
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(ms));
        }
    }

    /// Thin level bar, -60..0 dB.
    pub fn meter(ui: &mut egui::Ui, level: f32, running: bool) {
        let db = 20.0 * level.max(1e-6).log10();
        let frac = if running { ((db + 60.0) / 60.0).clamp(0.0, 1.0) } else { 0.0 };
        let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 4.0), egui::Sense::hover());
        let p = ui.painter();
        p.rect_filled(rect, 2.0, FIELD);
        if frac > 0.0 {
            let color = if level > 0.97 { RED } else if db > -12.0 { YELLOW } else { GREEN };
            let mut fill = rect;
            fill.set_width(rect.width() * frac);
            p.rect_filled(fill, 2.0, color);
        }
    }
}

const WIN_W: f32 = 440.0;
const PAD_X: f32 = 20.0;
const PAD_Y: f32 = 18.0;

/// Size the window to its content: fixed width, height that grows and shrinks with what is shown
/// (e.g. opening "More"), capped to the screen. No page scroll bar unless the screen is too short.
fn fit_window(ctx: &egui::Context, want_h: f32) {
    // screen_rect, not viewport().inner_rect: on Wayland the window position is unknown, so
    // inner_rect is None there and the window would never be resized.
    let (cur, monitor) = ctx.input(|i| (i.screen_rect().size(), i.viewport().monitor_size));
    let max_h = monitor.map_or(f32::INFINITY, |m| m.y - 80.0);
    let want = egui::vec2(WIN_W, want_h.ceil().min(max_h).max(240.0));
    if (cur.x - want.x).abs() > 1.0 || (cur.y - want.y).abs() > 1.0 {
        // Pin min = max = wanted size (so the user can't drag it out of shape), then resize.
        // Not `resizable(false)`: on Wayland that freezes the first size and ignores InnerSize.
        // Order matters so min never exceeds max: raise max first when growing, lower min first when shrinking.
        let growing = want.y > cur.y;
        let (first, second) = if growing {
            (egui::ViewportCommand::MaxInnerSize(want), egui::ViewportCommand::MinInnerSize(want))
        } else {
            (egui::ViewportCommand::MinInnerSize(want), egui::ViewportCommand::MaxInnerSize(want))
        };
        ctx.send_viewport_cmd(first);
        ctx.send_viewport_cmd(second);
        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(want));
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
        let mut content_h = 0.0;

        egui::CentralPanel::default()
            .frame(egui::Frame::central_panel(&ctx.style()).inner_margin(egui::Margin::symmetric(PAD_X, PAD_Y)))
            .show(ctx, |ui| {
            // The window fits its content (see fit_window); this only scrolls, bar hidden, on a too-short screen.
            let out = egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
                .show(ui, |ui| {
            // ---- header: name + state, start/stop ----
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.label(egui::RichText::new("Sys2Mic").heading().strong());
                    let (text, color) = if self.status.starts_with("Error") {
                        ("Error", theme::RED)
                    } else if running {
                        ("Sending to System-to-Mic", theme::GREEN)
                    } else {
                        ("Off", ui.visuals().weak_text_color())
                    };
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        theme::dot(ui, color);
                        ui.label(egui::RichText::new(text).small().color(color));
                    });
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let (text, fill) = if running { ("Stop", theme::RED.gamma_multiply(0.85)) } else { ("Start", theme::ACCENT) };
                    let btn = egui::Button::new(egui::RichText::new(text).size(15.0).strong().color(egui::Color32::WHITE))
                        .fill(fill)
                        .rounding(18.0);
                    if ui.add_sized([96.0, 36.0], btn).clicked() {
                        toggle = true;
                    }
                });
            });
            ui.add_space(6.0);
            let lvl = self.route.as_ref().and_then(|r| r.meter.as_ref()).map_or(0.0, |m| m.level());
            let game = self.route.as_ref().and_then(|r| r.moved.first().cloned()).unwrap_or_else(|| "Game / call".into());
            let apps_label = if !self.cfg.only_apps {
                "All audio".to_string()
            } else {
                match self.cfg.apps.len() {
                    0 => "No apps".into(),
                    1 => self.cfg.known_apps.iter().find(|(k, _)| k == &self.cfg.apps[0]).map_or(self.cfg.apps[0].clone(), |(_, l)| l.clone()),
                    n => format!("{n} apps"),
                }
            };
            theme::flow(ui, &theme::Flow {
                running,
                apps: &apps_label,
                apps_on: running && !self.cfg.sys_muted && !(self.cfg.only_apps && self.cfg.apps.is_empty()),
                voice_on: running && self.cfg.include_mic && !self.cfg.mic_muted && !self.cfg.mic.is_empty(),
                game: &game,
                hear_on: self.hear.is_some(),
                listen_on: running && self.cfg.listen,
                level: lvl,
            });
            if self.status.starts_with("Error") || self.status.contains("moved") {
                let c = if self.status.starts_with("Error") { theme::RED } else { ui.visuals().weak_text_color() };
                ui.label(egui::RichText::new(&self.status).small().color(c));
            }

            // ---- what gets sent ----
            theme::section(ui, "Send");
            ui.add_enabled_ui(!running, |ui| {
                cfg_changed |= theme::segmented(ui, &mut self.cfg.only_apps, (true, "Selected apps"), (false, "All audio"));
            });
            if self.cfg.only_apps {
                cfg_changed |= self.app_picker(ui);
            } else {
                cfg_changed |= Self::picker(ui, "out", &self.outputs, &mut self.cfg.output, !running);
            }
            vol_changed |= Self::volume_row(ui, "Volume", &mut self.cfg.sys_vol, Some(&mut self.cfg.sys_muted), 200.0);

            // ---- your microphone ----
            theme::section(ui, "Microphone");
            let hearing = self.hear.is_some();
            cfg_changed |= Self::picker(ui, "mic", &self.mics, &mut self.cfg.mic, !running && !hearing);
            cfg_changed |= theme::switch_row(ui, "Mix my voice in", &mut self.cfg.include_mic, !running, "Send your real mic together with the apps.");
            if self.cfg.include_mic {
                vol_changed |= Self::volume_row(ui, "Volume", &mut self.cfg.mic_vol, Some(&mut self.cfg.mic_muted), 200.0);
            }
            let mut want = hearing;
            if theme::switch_row(
                ui,
                "Hear myself",
                &mut want,
                !self.cfg.mic.is_empty() && !self.cfg.hear_out.is_empty(),
                "Plays your mic in your headphones with almost no delay. Use headphones, not speakers.",
            ) {
                hear_toggled = Some(want);
            }
            if hearing {
                let lvl = self.hear.as_ref().map_or(0.0, |h| h.level());
                theme::meter(ui, lvl, true);
                hear_vol_changed |= Self::volume_row(ui, "Level", &mut self.cfg.hear_vol, None, 150.0);
            }

            // ---- everything else ----
            ui.add_space(10.0);
            egui::CollapsingHeader::new(egui::RichText::new("More").small().strong().color(ui.visuals().weak_text_color()))
                .default_open(false)
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.add_sized([theme::LABEL_W, 20.0], egui::Label::new(egui::RichText::new("Hear on").weak()));
                        cfg_changed |= Self::picker(ui, "hear_out", &self.outputs, &mut self.cfg.hear_out, !hearing);
                    });
                    ui.add_enabled_ui(!running, |ui| {
                        cfg_changed |= theme::switch_row(
                            ui,
                            "Move recording apps onto System-to-Mic",
                            &mut self.cfg.make_default,
                            !running,
                            "For games like CS2 that have no microphone picker. Your system's default mic is never changed.",
                        );
                        ui.horizontal(|ui| {
                            ui.add_sized([theme::LABEL_W, 20.0], egui::Label::new(egui::RichText::new("Latency").weak()));
                            ui.spacing_mut().slider_width = (ui.available_width() - 70.0).max(60.0);
                            cfg_changed |= ui.add(egui::Slider::new(&mut self.cfg.latency_ms, 5..=200).suffix(" ms")).changed();
                        });
                    });

                    // In only-apps mode nothing is taken from an output's monitor, so any output is safe.
                    let conflict = !self.cfg.only_apps && !self.cfg.listen_out.is_empty() && self.cfg.listen_out == self.cfg.output;
                    ui.add_space(6.0);
                    let mut want = self.cfg.listen;
                    if theme::switch_row(
                        ui,
                        "Listen to what's sent",
                        &mut want,
                        running && !conflict && !self.cfg.listen_out.is_empty(),
                        "Replays the whole mic, after a delay, so you can check it. Turn it off while gaming: it doubles everything you hear.",
                    ) {
                        listen_toggled = Some(want);
                    }
                    ui.horizontal(|ui| {
                        ui.add_sized([theme::LABEL_W, 20.0], egui::Label::new(egui::RichText::new("Play on").weak()));
                        cfg_changed |= Self::picker(ui, "listen_out", &self.outputs, &mut self.cfg.listen_out, !self.cfg.listen);
                    });
                    if conflict {
                        ui.colored_label(theme::YELLOW, "Pick another output: the same one would feed back.");
                    }
                    vol_changed |= Self::volume_row(ui, "Volume", &mut self.cfg.listen_vol, None, 150.0);
                    ui.horizontal(|ui| {
                        ui.add_sized([theme::LABEL_W, 20.0], egui::Label::new(egui::RichText::new("Delay").weak()));
                        ui.spacing_mut().slider_width = (ui.available_width() - 70.0).max(60.0);
                        let r = ui.add(egui::Slider::new(&mut self.cfg.listen_delay_ms, 0..=2000).suffix(" ms").step_by(10.0));
                        if r.drag_stopped() || (r.changed() && !r.dragged()) {
                            delay_changed = true;
                        }
                    });
                    ui.add_space(4.0);
                    ui.add_enabled_ui(!running, |ui| {
                        if ui.button("Refresh devices").clicked() {
                            self.refresh();
                        }
                    });
                });
            });
            content_h = out.content_size.y;
        });
        fit_window(ctx, content_h + 2.0 * PAD_Y);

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
            {
                let mut a = self.apps.lock().unwrap();
                a.link_to = None;
                a.capture_to = None;
            }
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
            .with_inner_size([WIN_W, 640.0]) // the height then follows the content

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
