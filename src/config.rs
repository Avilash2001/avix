//! User configuration: boost profiles + global safety lists.
//! Stored as JSON at %LOCALAPPDATA%\Avix\config.json.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum PowerPlan {
    Keep,
    HighPerformance,
    #[default]
    AvixUltimate,
}

impl PowerPlan {
    pub const ALL: [PowerPlan; 3] = [PowerPlan::AvixUltimate, PowerPlan::HighPerformance, PowerPlan::Keep];
    pub fn label(self) -> &'static str {
        match self {
            PowerPlan::Keep => "Don't change",
            PowerPlan::HighPerformance => "High Performance",
            PowerPlan::AvixUltimate => "Avix Ultimate (tuned)",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum TargetPriority {
    Keep,
    #[default]
    AboveNormal,
    High,
}

impl TargetPriority {
    pub const ALL: [TargetPriority; 3] = [TargetPriority::AboveNormal, TargetPriority::High, TargetPriority::Keep];
    pub fn label(self) -> &'static str {
        match self {
            TargetPriority::Keep => "Don't change",
            TargetPriority::AboveNormal => "Above normal (recommended)",
            TargetPriority::High => "High",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Profile {
    pub name: String,
    pub enabled: bool,
    /// Executable names (lowercase) that activate this profile.
    pub triggers: Vec<String>,
    /// Only activate while a trigger uses at least this much CPU (% of one core). 0 = always.
    pub min_cpu_core_percent: f32,
    pub power_plan: PowerPlan,
    pub priority: TargetPriority,
    /// Hold back background apps that compete with the app being boosted.
    pub throttle_background: bool,
    /// Also hold back background apps that are idle. Off (the default) = only the ones that are
    /// actually using the CPU or disk; idle apps gain nothing from it and some of them sit in
    /// the keyboard's path (hotkey tools, overlays, peripheral software).
    pub throttle_idle: bool,
    /// Keep background apps on a few "background cores", so the rest stay clear for the game.
    pub steer_background: bool,
    /// Put throttled apps in EcoQoS ("Efficiency mode").
    pub efficiency_mode: bool,
    /// Give throttled apps low disk I/O priority.
    pub lower_io_priority: bool,
    /// Apps to keep snappy (Above normal) alongside the target, e.g. OBS.
    pub companions: Vec<String>,
    /// Services to pause while boosting (restarted afterwards).
    pub pause_services: Vec<String>,
    /// Apps to close when the boost starts (not restarted).
    pub close_apps: Vec<String>,
    /// Request 0.5 ms system timer resolution while boosting.
    pub timer_resolution: bool,
    /// Purge the standby list when free memory runs low.
    pub standby_cleaner: bool,
    /// When RAM runs low, free memory held by throttled background apps (they page it back in
    /// as needed).
    pub trim_memory: bool,
}

impl Default for Profile {
    fn default() -> Self {
        Self {
            name: "New profile".into(),
            enabled: true,
            triggers: Vec::new(),
            min_cpu_core_percent: 0.0,
            power_plan: PowerPlan::AvixUltimate,
            priority: TargetPriority::AboveNormal,
            throttle_background: true,
            throttle_idle: false,
            steer_background: true,
            efficiency_mode: true,
            lower_io_priority: true,
            companions: Vec::new(),
            pause_services: Vec::new(),
            close_apps: Vec::new(),
            timer_resolution: false,
            standby_cleaner: false,
            trim_memory: true,
        }
    }
}

/// Dashboard colour scheme. `System` follows Windows' app mode (Settings > Personalization > Colors).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum UiTheme {
    #[default]
    System,
    Light,
    Dark,
}

impl UiTheme {
    pub const ALL: [UiTheme; 3] = [UiTheme::System, UiTheme::Light, UiTheme::Dark];
    pub fn label(self) -> &'static str {
        match self {
            UiTheme::System => "System",
            UiTheme::Light => "Light",
            UiTheme::Dark => "Dark",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Config {
    /// Boost any game Windows has recognised (Game Bar's list), even if it isn't in a profile.
    pub windows_games: bool,
    /// Boost apps running from a game store's library (Steam, Epic, GOG, ...) or a "Games" folder.
    pub library_games: bool,
    /// Boost the app you're using when it keeps the GPU's 3D engine busy.
    pub gpu_games: bool,
    /// Boost any app that goes fullscreen (games not in a profile yet).
    pub auto_fullscreen: bool,
    pub fullscreen_profile: String,
    pub fullscreen_ignore: Vec<String>,
    /// Never modified by Avix, ever.
    pub never_touch: Vec<String>,
    /// Games with kernel anti-cheat: Avix never opens a handle to them.
    pub anticheat_protected: Vec<String>,
    /// Service-session processes that are still worth throttling while boosting.
    pub background_hogs: Vec<String>,
    /// Ctrl+Alt+B toggles "Boost now".
    pub hotkey: bool,
    pub notifications: bool,
    /// Ask GitHub once a day whether a newer Avix is out (only after the user agreed on first run).
    pub check_updates: bool,
    /// The first-run notice (what Avix changes, what it sends) has been seen and answered.
    pub welcomed: bool,
    /// Laptops: make games Avix boosts run on the dedicated GPU (Windows graphics preference).
    pub prefer_dgpu: bool,
    pub poll_interval_ms: u64,
    pub standby_min_mb: u64,
    pub free_memory_below_mb: u64,
    pub ping_host: String,
    pub profiles: Vec<Profile>,
    /// Dashboard only: colour scheme (saved as soon as it changes; the engine ignores it).
    pub theme: UiTheme,
    /// Dashboard only: short transitions (page changes, hover, toasts). Off = everything snaps.
    pub animations: bool,
    /// Dashboard only: on how many different days the dashboard was opened (counted up to
    /// STAR_CARD_AFTER_DAYS), and the last of them (days since 1970, UTC). Drives the one-time
    /// "star Avix on GitHub" card.
    pub open_days: u32,
    pub last_open_day: u64,
    /// Dashboard only: that card was answered (starred or dismissed), so it never shows again.
    pub star_card_done: bool,
    /// While boosting, measure the game's frame times (from Windows' own graphics events, never
    /// from inside the game) and work out what each stutter coincided with.
    pub frame_stats: bool,
    /// Which defaults this file was last upgraded to (see `Config::migrate`). Files written
    /// before versions existed count as 0.
    #[serde(default)]
    pub config_version: u32,
    /// What `migrate` changed on this load, for the engine's activity log. Never saved.
    #[serde(skip)]
    pub migration_notes: Vec<String>,
}

/// Bumped when shipped defaults change in a way existing config files should follow.
pub const CONFIG_VERSION: u32 = 1;

/// The dashboard asks for a GitHub star once, after it was opened on this many different days.
pub const STAR_CARD_AFTER_DAYS: u32 = 3;

fn s(list: &[&str]) -> Vec<String> {
    list.iter().map(|x| x.to_lowercase()).collect()
}

pub const SUGGESTED_SERVICES: &[(&str, &str)] = &[
    ("wuauserv", "Windows Update"),
    ("UsoSvc", "Update Orchestrator"),
    ("DoSvc", "Delivery Optimization (update P2P)"),
    ("BITS", "Background Intelligent Transfer"),
    ("WSearch", "Windows Search indexer"),
    ("SysMain", "SysMain / Superfetch"),
    ("Spooler", "Print Spooler"),
    ("DiagTrack", "Telemetry"),
];

pub const SUGGESTED_CLOSE_APPS: &[&str] = &[
    "onedrive.exe",
    "teams.exe",
    "ms-teams.exe",
    "msedgewebview2.exe",
    "phoneexperiencehost.exe",
    "widgets.exe",
    "steamwebhelper.exe",
    "epicgameslauncher.exe",
    "spotify.exe",
];

impl Default for Config {
    fn default() -> Self {
        Self {
            windows_games: true,
            library_games: true,
            gpu_games: true,
            auto_fullscreen: true,
            fullscreen_profile: "Gaming".into(),
            fullscreen_ignore: s(&[
                "chrome.exe", "msedge.exe", "firefox.exe", "brave.exe", "opera.exe", "opera_gx.exe",
                "vivaldi.exe", "vlc.exe", "mpv.exe", "potplayermini64.exe", "mpc-hc64.exe",
                "microsoft.media.player.exe", "applicationframehost.exe", "powerpnt.exe",
                "explorer.exe", "searchhost.exe", "startmenuexperiencehost.exe", "lockapp.exe",
                "shellexperiencehost.exe", "avix.exe", "netflix.exe", "code.exe",
            ]),
            never_touch: s(&[
                // Windows core
                "system", "registry", "idle", "memory compression", "secure system", "smss.exe",
                "csrss.exe", "wininit.exe", "winlogon.exe", "services.exe", "lsass.exe", "lsaiso.exe",
                "svchost.exe", "dwm.exe", "fontdrvhost.exe", "audiodg.exe", "explorer.exe",
                "sihost.exe", "ctfmon.exe", "conhost.exe", "taskmgr.exe", "textinputhost.exe",
                "msmpeng.exe", "nissrv.exe", "mpdefendercoreservice.exe", "securityhealthservice.exe",
                "securityhealthsystray.exe", "smartscreen.exe", "wudfhost.exe", "avix.exe",
                // anti-cheat & game launchers
                "vgc.exe", "vgtray.exe", "riotclientservices.exe", "riotclientux.exe",
                "riotclientuxrender.exe", "riotclientcrashhandler.exe", "easyanticheat.exe",
                "easyanticheat_eos.exe", "eaanticheat.gameservice.exe", "beservice.exe",
                "beservice_x64.exe", "faceit.exe", "faceitservice.exe", "faceitclient.exe",
                // voice & audio
                "discord.exe", "discordptb.exe", "discordcanary.exe", "ts3client_win64.exe",
                "teamspeak.exe", "voicemeeter.exe", "voicemeeterpro.exe", "voicemeeter8.exe",
                "voicemeeter8x64.exe",
                // peripherals (input latency!)
                "lghub.exe", "lghub_agent.exe", "lghub_system_tray.exe", "logioptionsplus_agent.exe",
                "razer synapse 3.exe", "razer synapse service process.exe", "razercentralservice.exe",
                "icue.exe", "steelseriesgg.exe", "steelseriesengine.exe", "wootility.exe",
                // GPU drivers & capture
                "nvcontainer.exe", "nvdisplay.container.exe", "nvidia overlay.exe", "nvidia share.exe",
                "nvidia app.exe", "amdrsserv.exe", "radeonsoftware.exe", "atieclxx.exe", "amdow.exe",
            ]),
            anticheat_protected: s(&[
                "valorant-win64-shipping.exe", "valorant.exe", "league of legends.exe",
                "fortniteclient-win64-shipping.exe", "r5apex.exe", "r5apex_dx12.exe", "cod.exe",
                "rainbowsix.exe", "rainbowsix_be.exe", "tslgame.exe", "destiny2.exe", "eldenring.exe",
                "escapefromtarkov.exe", "rustclient.exe", "dayz_x64.exe", "gta5.exe",
                "gta5_enhanced.exe", "marvel-win64-shipping.exe", "overwatch.exe", "bf2042.exe",
                "discovery.exe", "fc25.exe", "fc26.exe",
            ]),
            background_hogs: s(&[
                "searchindexer.exe", "searchprotocolhost.exe", "searchfilterhost.exe",
                "compattelrunner.exe", "mousocoreworker.exe", "tiworker.exe", "wsappx.exe",
                "msiexec.exe", "dismhost.exe", "onedrive.exe",
            ]),
            hotkey: true,
            notifications: false,
            check_updates: true,
            welcomed: false,
            prefer_dgpu: true,
            poll_interval_ms: 2000,
            standby_min_mb: 1024,
            free_memory_below_mb: 1024,
            ping_host: "1.1.1.1".into(),
            theme: UiTheme::System,
            animations: true,
            open_days: 0,
            last_open_day: 0,
            star_card_done: false,
            frame_stats: true,
            config_version: CONFIG_VERSION,
            migration_notes: Vec::new(),
            profiles: vec![
                Profile {
                    name: "Gaming".into(),
                    triggers: s(&[
                        "VALORANT-Win64-Shipping.exe", "cs2.exe", "FortniteClient-Win64-Shipping.exe",
                        "r5apex.exe", "r5apex_dx12.exe", "League of Legends.exe", "Overwatch.exe",
                        "RainbowSix.exe", "cod.exe", "GTA5.exe", "GTA5_Enhanced.exe", "RocketLeague.exe",
                        "dota2.exe", "Marvel-Win64-Shipping.exe", "eldenring.exe", "destiny2.exe",
                        "TslGame.exe", "EscapeFromTarkov.exe", "RustClient.exe", "Cyberpunk2077.exe",
                        "bg3.exe", "bg3_dx11.exe", "helldivers2.exe", "deadlock.exe",
                        "Minecraft.Windows.exe", "Discovery.exe",
                    ]),
                    min_cpu_core_percent: 0.0,
                    power_plan: PowerPlan::AvixUltimate,
                    priority: TargetPriority::AboveNormal,
                    throttle_background: true,
                    throttle_idle: false,
                    steer_background: true,
                    efficiency_mode: true,
                    lower_io_priority: true,
                    companions: s(&["obs64.exe", "obs32.exe", "streamlabs obs.exe", "streamlabs desktop.exe"]),
                    pause_services: vec!["wuauserv".into(), "UsoSvc".into(), "DoSvc".into(), "BITS".into()],
                    close_apps: Vec::new(),
                    timer_resolution: false,
                    standby_cleaner: false,
                    trim_memory: true,
                    enabled: true,
                },
                Profile {
                    name: "Streaming".into(),
                    triggers: s(&["obs64.exe", "obs32.exe", "streamlabs obs.exe", "streamlabs desktop.exe", "xsplit.core.exe"]),
                    min_cpu_core_percent: 0.0,
                    power_plan: PowerPlan::AvixUltimate,
                    priority: TargetPriority::AboveNormal,
                    throttle_background: true,
                    throttle_idle: false,
                    steer_background: true,
                    efficiency_mode: true,
                    lower_io_priority: true,
                    companions: Vec::new(),
                    pause_services: vec!["wuauserv".into(), "DoSvc".into(), "BITS".into()],
                    close_apps: Vec::new(),
                    timer_resolution: false,
                    standby_cleaner: false,
                    trim_memory: true,
                    enabled: true,
                },
                Profile {
                    name: "AI / Compute".into(),
                    triggers: s(&[
                        "ollama.exe", "ollama_llama_server.exe", "llama-server.exe", "llama-cli.exe",
                        "lm studio.exe", "lms.exe", "koboldcpp.exe", "jan.exe", "gpt4all.exe",
                        "comfyui.exe", "blender.exe",
                    ]),
                    min_cpu_core_percent: 20.0,
                    power_plan: PowerPlan::AvixUltimate,
                    priority: TargetPriority::AboveNormal,
                    throttle_background: true,
                    throttle_idle: false,
                    // a model run wants every core
                    steer_background: false,
                    efficiency_mode: true,
                    lower_io_priority: false,
                    companions: Vec::new(),
                    pause_services: vec!["wuauserv".into(), "DoSvc".into()],
                    close_apps: Vec::new(),
                    timer_resolution: false,
                    standby_cleaner: false,
                    trim_memory: true,
                    enabled: true,
                },
                create_profile(),
            ],
        }
    }
}

pub const CREATE_PROFILE_NAME: &str = "Create & build";

/// Rendering, video export, 3D and big compiles: boosted only while they're actually working.
fn create_profile() -> Profile {
    Profile {
        name: CREATE_PROFILE_NAME.into(),
        triggers: s(&[
            "resolve.exe", "adobe premiere pro.exe", "afterfx.exe", "adobe media encoder.exe", "aerender.exe",
            "houdini.exe", "houdinifx.exe", "maya.exe", "3dsmax.exe", "cinema 4d.exe", "unrealeditor.exe",
            "ue4editor.exe", "shadercompileworker.exe", "unity.exe", "handbrake.exe", "ffmpeg.exe", "cl.exe",
            "clang.exe", "clang-cl.exe", "rustc.exe", "msbuild.exe", "cc1plus.exe",
        ]),
        min_cpu_core_percent: 50.0,
        power_plan: PowerPlan::AvixUltimate,
        // builds and renders are many processes: raising one of them changes nothing
        priority: TargetPriority::Keep,
        throttle_background: true,
        throttle_idle: false,
        // a render or a build wants every core
        steer_background: false,
        efficiency_mode: true,
        lower_io_priority: false,
        companions: Vec::new(),
        pause_services: vec!["wuauserv".into(), "DoSvc".into()],
        close_apps: Vec::new(),
        timer_resolution: false,
        standby_cleaner: false,
        trim_memory: true,
        enabled: true,
    }
}

impl Config {
    pub fn path() -> PathBuf {
        crate::sys::data_dir().join("config.json")
    }

    pub fn load() -> Self {
        let mut c: Config = match std::fs::read_to_string(Self::path()) {
            Ok(t) => {
                // Notepad & PowerShell 5 like to add a UTF-8 BOM.
                let t = t.trim_start_matches('\u{feff}');
                match serde_json::from_str(t) {
                    Ok(c) => c,
                    Err(e) => {
                        crate::logging::log(&format!("config.json is invalid ({e}) - using defaults until it's fixed"));
                        Config::default()
                    }
                }
            }
            Err(_) => Config::default(),
        };
        c.normalize();
        if c.migrate() || !Self::path().exists() {
            let _ = c.save();
        }
        c
    }

    /// Bring a config written by an older Avix up to today's defaults where the old default
    /// turned out to do more harm than good. Each step runs once; anything changed back
    /// afterwards stays changed. Returns true when the file needs saving.
    pub fn migrate(&mut self) -> bool {
        if self.config_version >= CONFIG_VERSION {
            return false;
        }
        if self.config_version < 1 {
            // v0.1.9. High priority: Windows' own docs warn it starves other apps, the ones
            // that handle hotkeys, voice and peripherals included. The standby cleaner: with the
            // old 2 GB threshold it emptied the file cache about once a minute on most PCs,
            // which makes games re-read their files from disk.
            let (mut prio, mut standby) = (false, false);
            for p in &mut self.profiles {
                if p.priority == TargetPriority::High {
                    p.priority = TargetPriority::AboveNormal;
                    prio = true;
                }
                if std::mem::take(&mut p.standby_cleaner) {
                    standby = true;
                }
            }
            if self.free_memory_below_mb == 2048 {
                self.free_memory_below_mb = 1024;
            }
            // the new profile for creative and build work, minus apps already in another profile
            if !self.profiles.is_empty() && self.profile(CREATE_PROFILE_NAME).is_none() {
                let mut p = create_profile();
                p.triggers.retain(|t| !self.profiles.iter().any(|x| x.triggers.contains(t)));
                self.profiles.push(p);
                self.migration_notes.push(format!(
                    "Added a '{CREATE_PROFILE_NAME}' profile: video export, 3D rendering and big compiles are boosted while they're working (edit or switch it off in Profiles)"
                ));
            }
            if prio {
                self.migration_notes.push(
                    "Updated your profiles: boosted apps now run at Above normal priority instead of High, which could starve hotkey, voice and peripheral apps (change it back in Profiles if you prefer)".into(),
                );
            }
            if standby {
                self.migration_notes.push(
                    "Updated your profiles: the standby memory cleaner is now off. It emptied the file cache far too often, which makes games re-read files from disk (turn it back on in Profiles if your PC needs it)".into(),
                );
            }
        }
        self.config_version = CONFIG_VERSION;
        true
    }

    pub fn save(&self) -> Result<(), String> {
        let text = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        let tmp = Self::path().with_extension("json.tmp");
        std::fs::write(&tmp, text).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, Self::path()).map_err(|e| e.to_string())
    }

    /// Lowercase + dedupe every exe list so matching is a plain string compare.
    pub fn normalize(&mut self) {
        fn norm(v: &mut Vec<String>) {
            for x in v.iter_mut() {
                *x = x.trim().to_lowercase();
            }
            v.retain(|x| !x.is_empty());
            let mut seen = std::collections::HashSet::new();
            v.retain(|x| seen.insert(x.clone()));
        }
        norm(&mut self.fullscreen_ignore);
        norm(&mut self.never_touch);
        norm(&mut self.anticheat_protected);
        norm(&mut self.background_hogs);
        for p in &mut self.profiles {
            norm(&mut p.triggers);
            norm(&mut p.companions);
            norm(&mut p.close_apps);
            p.pause_services.retain(|x| !x.trim().is_empty());
        }
        self.poll_interval_ms = self.poll_interval_ms.clamp(500, 10_000);
    }

    pub fn profile(&self, name: &str) -> Option<&Profile> {
        self.profiles.iter().find(|p| p.name.eq_ignore_ascii_case(name))
    }
}

pub fn contains(list: &[String], name_lc: &str) -> bool {
    list.iter().any(|x| x == name_lc)
}

/// Apps that sit in the keyboard and mouse path: hotkey and remapping tools, overlays that
/// listen for a key, controller mappers, and the peripheral makers' own software. Windows asks
/// every one of them about every key press and waits for the answer, so slowing one down delays
/// your keyboard for the whole PC. Avix never changes these, whatever the lists in Settings say.
const INPUT_PATH_PREFIXES: &[&str] = &[
    // hotkeys, remapping, macros
    "autohotkey", "powertoys", "sharpkeys", "keytweak", "xmousebuttoncontrol", "rewasd", "joytokey", "antimicro",
    "ds4windows", "dsx", "x360ce", "inputmapper", "betterjoy", "displayfusion", "espanso", "kanata", "komorebi",
    // peripheral makers
    "lghub", "logi", "lcore", "razer", "rzsdk", "steelseries", "icue", "corsair", "wooting", "hyperx", "ngenuity",
    "armoury", "armourycrate", "asus_framework", "rogliveservice", "roccat", "swarm", "glorious", "keychron", "ducky",
    "zowie", "pulsar", "finalmouse", "endgame", "xpanel", "msi.centralserver", "msi_led", "dragoncenter", "omen",
    "alienware", "awcc", "nahimic", "sonar", "elgato", "streamdeck", "wacom", "tobii", "3dxware", "cooler master",
    "masterplus", "thermaltake", "nzxt cam", "signalrgb", "openrgb", "aura", "lightingservice", "bloody", "redragon",
    "aula", "akko", "epomaker", "vgn", "attack shark", "lamzu", "ninjutso", "vaxee", "gwolves", "fantech",
    // voice (push-to-talk) and overlays that wait for a key
    "voicemod", "krisp", "mumble", "ventrilo", "overwolf", "medal", "outplayed", "playstv", "gamebar", "xboxgamebar",
    "gameoverlayui", "rtss", "msiafterburner", "fraps", "capframex", "presentmon",
];

const INPUT_PATH_NAMES: &[&str] = &[
    "ctfmon.exe", "textinputhost.exe", "tabtip.exe", "osk.exe", "wudfhost.exe", "csrss.exe", "dwm.exe", "audiodg.exe",
    "steam.exe", "magnify.exe", "narrator.exe", "inputpersonalization.exe", "shellhost.exe", "taskhostw.exe",
];

pub fn is_input_path(name_lc: &str) -> bool {
    INPUT_PATH_NAMES.contains(&name_lc) || INPUT_PATH_PREFIXES.iter().any(|p| name_lc.starts_with(p))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_configs_follow_the_new_defaults_once() {
        // a v0.1.8 file: no config_version, High priority, standby cleaner on
        let old = r#"{"free_memory_below_mb":2048,"profiles":[{"name":"Gaming","priority":"High","standby_cleaner":true}]}"#;
        let mut c: Config = serde_json::from_str(old).unwrap();
        assert_eq!(c.config_version, 0);
        assert!(c.migrate());
        assert_eq!(c.profiles[0].priority, TargetPriority::AboveNormal);
        assert!(!c.profiles[0].standby_cleaner);
        assert!(!c.profiles[0].throttle_idle && c.profiles[0].steer_background, "new options take their defaults");
        assert_eq!((c.free_memory_below_mb, c.config_version, c.migration_notes.len()), (1024, CONFIG_VERSION, 3));
        assert_eq!(c.profiles.len(), 2, "the Create & build profile was added");
        assert_eq!(c.profiles[1].name, CREATE_PROFILE_NAME);

        // the user turns High back on: it stays
        c.profiles[0].priority = TargetPriority::High;
        let saved = serde_json::to_string(&c).unwrap();
        let mut again: Config = serde_json::from_str(&saved).unwrap();
        assert!(!again.migrate());
        assert_eq!(again.profiles[0].priority, TargetPriority::High);
        assert!(again.migration_notes.is_empty());
    }

    #[test]
    fn fresh_configs_need_no_migration() {
        let mut c = Config::default();
        assert!(!c.migrate());
        assert!(c.profiles.iter().all(|p| p.priority != TargetPriority::High && !p.standby_cleaner));
    }

    #[test]
    fn input_software_is_recognised() {
        for n in ["autohotkey64.exe", "powertoys.keyboardmanagerengine.exe", "lghub_agent.exe", "razerappengine.exe", "ctfmon.exe", "steam.exe", "rtss.exe"] {
            assert!(is_input_path(n), "{n}");
        }
        for n in ["chrome.exe", "steamwebhelper.exe", "spotify.exe", "code.exe", "onedrive.exe"] {
            assert!(!is_input_path(n), "{n}");
        }
    }
}
