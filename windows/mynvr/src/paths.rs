//! Where MyNVR's files are, like frigate/const.py on Windows.

use std::env;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// An absolute path with forward slashes, from an environment variable or a
/// default, like _windows_dir in frigate/const.py.
fn dir_from_env(var: &str, default: impl FnOnce() -> String) -> String {
    let value = env::var(var)
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(default);
    let path = PathBuf::from(&value);
    let absolute = if path.is_absolute() {
        path
    } else {
        env::current_dir().map(|d| d.join(&path)).unwrap_or(path)
    };
    absolute.to_string_lossy().replace('\\', "/")
}

/// The folders MyNVR uses.
#[derive(Debug, Clone)]
pub struct Paths {
    /// The folder of the frigate package and of windows\bin
    pub install_dir: String,
    /// The Python that runs MyNVR's core
    pub python: String,
    pub data_dir: String,
    pub config_dir: String,
    pub media_dir: String,
    pub cache_dir: String,
    pub shm_dir: String,
    pub log_dir: String,
    pub ffmpeg_dir: String,
}

impl Paths {
    pub fn go2rtc_config_path(&self) -> String {
        format!("{}/go2rtc.yaml", self.shm_dir)
    }

    pub fn stopping_flag_path(&self) -> String {
        format!("{}/.frigate-is-stopping", self.shm_dir)
    }
}

/// The folder of the running program.
pub fn exe_dir() -> PathBuf {
    env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// The install folder and its Python: app and python next to the program in
/// the standalone folder, or the checkout and its .venv for a development
/// build, found from the folder of the program upward.
fn find_install() -> (String, String) {
    let exe = exe_dir();
    let standalone = exe.join("app");

    if standalone.join("frigate").join("const.py").is_file() {
        return (
            standalone.to_string_lossy().into_owned(),
            exe.join("python")
                .join("python.exe")
                .to_string_lossy()
                .into_owned(),
        );
    }

    for dir in exe.ancestors() {
        if dir.join("frigate").join("const.py").is_file() {
            return (
                dir.to_string_lossy().into_owned(),
                dir.join(".venv")
                    .join("Scripts")
                    .join("python.exe")
                    .to_string_lossy()
                    .into_owned(),
            );
        }
    }

    (
        standalone.to_string_lossy().into_owned(),
        exe.join("python")
            .join("python.exe")
            .to_string_lossy()
            .into_owned(),
    )
}

pub fn paths() -> &'static Paths {
    static PATHS: OnceLock<Paths> = OnceLock::new();

    PATHS.get_or_init(|| {
        let (install, python) = find_install();
        let install_dir = dir_from_env("FRIGATE_INSTALL_DIR", || install);
        let python = env::var("MYNVR_PYTHON")
            .ok()
            .filter(|v| !v.is_empty())
            .unwrap_or(python);
        let data_dir = dir_from_env("FRIGATE_DATA_DIR", || {
            let program_data = env::var("PROGRAMDATA").unwrap_or_else(|_| "C:/ProgramData".into());
            format!("{program_data}/MyNVR")
        });
        let config_dir = dir_from_env("FRIGATE_CONFIG_DIR", || format!("{data_dir}/config"));
        let media_dir = dir_from_env("FRIGATE_MEDIA_DIR", || format!("{data_dir}/media"));
        let cache_dir = dir_from_env("FRIGATE_CACHE_DIR", || format!("{data_dir}/cache"));
        let shm_dir = dir_from_env("FRIGATE_SHM_DIR", || format!("{data_dir}/shm"));
        let ffmpeg_dir = dir_from_env("FRIGATE_FFMPEG_DIR", || {
            format!("{install_dir}/windows/bin/ffmpeg")
        });

        Paths {
            log_dir: format!("{shm_dir}/logs"),
            install_dir,
            python,
            data_dir,
            config_dir,
            media_dir,
            cache_dir,
            shm_dir,
            ffmpeg_dir,
        }
    })
}

/// A path with backslashes, for showing and for Windows programs.
pub fn native(path: &str) -> String {
    path.replace('/', "\\")
}
