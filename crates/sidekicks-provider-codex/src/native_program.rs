//! The native Codex program behind the npm launcher, which the daemon starts itself so the
//! process it pins is the service, never a Node process that would leave the service unpinned,
//! with the variables the launcher would set on it.

use std::io;
use std::path::{Path, PathBuf};

use sidekicks_contracts::platform::Arch;
use sidekicks_platforms::{
    PathRules, PerSystem, ProgramStart, RUNNING_ARCH, is_native_command_path, real_path,
};
use sidekicks_provider::installation::UpdateSource;
use sidekicks_provider::spawned_version::start_resolved_build;
use sidekicks_std::file::bounded_read::{FileSnapshot, read_within_ceiling};

/// The npm launcher's script, in its package's `bin` folder.
const LAUNCHER_SCRIPT_NAME: &str = "codex.js";

/// The folder the launcher's script sits in.
const LAUNCHER_FOLDER_NAME: &str = "bin";

/// The folder Node finds packages in.
const NODE_MODULES_FOLDER_NAME: &str = "node_modules";

/// The launcher package's name, under `@openai`.
const LAUNCHER_PACKAGE_NAME: &str = "codex";

/// What the launcher names the running system by: Node's platform word, the target triple's
/// system part, and the native program's file name.
const SYSTEM_NAMES: PerSystem<(&str, &str, &str)> = PerSystem {
    macos: ("darwin", "apple-darwin", "codex"),
    linux: ("linux", "unknown-linux-musl", "codex"),
    windows: ("win32", "pc-windows-msvc", "codex.exe"),
};

/// The variable naming the launcher package's folder, every link resolved.
const PACKAGE_ROOT_ENVIRONMENT_NAME: &str = "CODEX_MANAGED_PACKAGE_ROOT";

/// The variable naming each package manager that installed Codex, one set to `1`.
const PACKAGE_MANAGER_ENVIRONMENT_NAMES: [&str; 4] = [
    "CODEX_MANAGED_BY_NPM",
    "CODEX_MANAGED_BY_BUN",
    "CODEX_MANAGED_BY_PNPM",
    "CODEX_MANAGED_BY_VITE_PLUS",
];

/// The package manager that installed Codex, as its launcher tells them apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PackageManager {
    /// Node's package manager.
    Npm,
    /// Bun's global installation.
    Bun,
    /// A pnpm install group.
    Pnpm,
    /// Vite+'s active package record.
    VitePlus,
}

/// The native Codex program a start runs, and what Codex's npm launcher would set on it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct CodexNativeProgram {
    /// The native program, every link resolved.
    program: PathBuf,
    /// The variables the launcher sets on the program it spawns, which tell Codex how it was
    /// installed: `CODEX_MANAGED_PACKAGE_ROOT` and the one `CODEX_MANAGED_BY_*` of the package
    /// manager; empty for a start that runs the native program already.
    launcher_environment: Vec<(String, String)>,
}

/// The native Codex program a service runs, with the arguments its start puts before any of the
/// caller's, which a command run beside the service, a sandboxed tool server's among them, takes
/// too.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CodexNativeCommand {
    /// The native program.
    pub(crate) program: PathBuf,
    /// The arguments before the caller's own: the start's leading arguments where its program is
    /// the native one, and none where the native program stands behind Codex's launcher.
    pub(crate) leading_arguments: Vec<String>,
}

impl CodexNativeCommand {
    /// Keep the resolved start intact for both the service and its sandboxed calls.
    pub(crate) fn of(start: &ProgramStart) -> Self {
        Self {
            program: start.program.clone(),
            leading_arguments: start
                .leading_arguments
                .iter()
                .map(|argument| argument.to_string_lossy().into_owned())
                .collect(),
        }
    }
}

impl CodexNativeProgram {
    /// Replaces the previous package root and package manager with the launcher's
    /// settings. A direct native launch keeps its original environment.
    fn set_launcher_environment(&self, environment: &mut Vec<(String, String)>) {
        if self.launcher_environment.is_empty() {
            return;
        }
        let rules = PathRules::NATIVE;
        environment.retain(|(name, _)| {
            let key = rules.environment_name_key(name);
            key != rules.environment_name_key(PACKAGE_ROOT_ENVIRONMENT_NAME)
                && !PACKAGE_MANAGER_ENVIRONMENT_NAMES
                    .iter()
                    .any(|managed| rules.environment_name_key(managed) == key)
        });
        environment.extend(self.launcher_environment.iter().cloned());
    }
}

/// The native program `start` runs, with `environment`, the provider's own. A start that runs
/// Codex's npm launcher, `bin/codex.js` (on Windows through the shim's `node`, its script the
/// first leading argument), gives the program the launcher would spawn, found as it finds it
/// (`codex-cli/bin/codex.js` in `openai/codex`): the package `@openai/codex-<Node platform>-<Node
/// arch>` resolved from the script's folder as Node resolves `<package>/package.json`, its
/// `vendor` folder, or the launcher package's own `vendor` beside `bin` when none resolves, then
/// `<target triple>/bin/codex` (`codex.exe` on Windows) in it; and the variables the launcher sets
/// on it, the package manager told apart as it tells them. Any other start is the native program
/// already. Reads the file system, so it runs on the daemon's spawner thread or in
/// `spawn_blocking`. Fails with the resolve's error, `NotFound` when the native program is
/// missing, and `InvalidData` for a launcher package folder that is not text.
fn resolve_codex_native_program(
    start: &ProgramStart,
    environment: &[(String, String)],
) -> io::Result<CodexNativeProgram> {
    let invoked_script = start.leading_arguments.first().unwrap_or(&start.program);
    if !is_native_command_path(invoked_script) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let script = real_path(invoked_script)?;
    let Some(launcher_folder) = launcher_folder(&script) else {
        return Ok(CodexNativeProgram {
            program: start.program.clone(),
            launcher_environment: Vec::new(),
        });
    };
    let (node_platform, triple_system, program_name) = *SYSTEM_NAMES.native();
    let (node_arch, triple_arch) = arch_names(RUNNING_ARCH);
    let platform_package = format!("codex-{node_platform}-{node_arch}");
    let launcher_package = launcher_folder.parent().unwrap_or(launcher_folder);
    let vendor = resolve_node_package(launcher_folder, &platform_package)
        .unwrap_or_else(|| launcher_package.to_path_buf())
        .join("vendor");
    let program = vendor
        .join(format!("{triple_arch}-{triple_system}"))
        .join("bin")
        .join(program_name);
    if !is_native_command_path(&program) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    if !program.try_exists()? {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "Codex's launcher names {}, which is missing; reinstalling Codex restores it",
                program.display()
            ),
        ));
    }
    let package_root = launcher_package.to_str().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "Codex's launcher package folder is not text",
        )
    })?;
    let invoked_folder = invoked_script.parent().unwrap_or(Path::new(""));
    let package_manager = detect_package_manager(
        launcher_package,
        launcher_folder,
        invoked_folder,
        environment,
    );
    Ok(CodexNativeProgram {
        program,
        launcher_environment: vec![
            (
                PACKAGE_ROOT_ENVIRONMENT_NAME.to_owned(),
                package_root.to_owned(),
            ),
            (
                package_manager.environment_name().to_owned(),
                "1".to_owned(),
            ),
        ],
    })
}

/// Apply the launcher's native selection to a version check or a service start.
/// Keep the configured command path for installation and version reporting.
pub(crate) fn prepare_native_program(
    start: &mut ProgramStart,
    environment: &mut Vec<(String, String)>,
) -> io::Result<()> {
    let native = resolve_codex_native_program(start, environment)?;
    native.set_launcher_environment(environment);
    if start.program != native.program {
        start.program = native.program;
        start.leading_arguments.clear();
    }
    Ok(())
}

impl PackageManager {
    /// The launcher alone can supply a package manager for an update. An inherited
    /// flag on a direct command would also force Codex to update a global package.
    pub(crate) async fn selected(source: UpdateSource<'_>) -> io::Result<Option<(Self, PathBuf)>> {
        let variable = |name| PathRules::NATIVE.environment_value(source.login, name);
        let Some(manager) = [Self::Npm, Self::Bun, Self::Pnpm, Self::VitePlus]
            .into_iter()
            .find(|manager| variable(manager.environment_name()).is_some())
        else {
            return Ok(None);
        };
        let environment = source.login.to_vec();
        read_within_ceiling(source.path, move |path| {
            let start = start_resolved_build(path, &environment)?;
            let native = resolve_codex_native_program(&start, &environment)?;
            let name = manager.environment_name();
            let launcher_value =
                |key| PathRules::NATIVE.environment_value(&native.launcher_environment, key);
            if launcher_value(name).is_none() {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            let root =
                launcher_value(PACKAGE_ROOT_ENVIRONMENT_NAME).ok_or(io::ErrorKind::InvalidData)?;
            Ok(Some((manager, PathBuf::from(root))))
        })
        .await
    }

    // The variable the launcher sets to `1` for this package manager.
    fn environment_name(self) -> &'static str {
        let [npm, bun, pnpm, vite_plus] = PACKAGE_MANAGER_ENVIRONMENT_NAMES;
        match self {
            Self::Npm => npm,
            Self::Bun => bun,
            Self::Pnpm => pnpm,
            Self::VitePlus => vite_plus,
        }
    }
}

// Node's word and the target triple's processor part for `arch`.
fn arch_names(arch: Arch) -> (&'static str, &'static str) {
    match arch {
        Arch::X64 => ("x64", "x86_64"),
        Arch::Arm64 => ("arm64", "aarch64"),
    }
}

// The `bin` folder `script` sits in, when it is Codex's npm launcher.
fn launcher_folder(script: &Path) -> Option<&Path> {
    let folder = script.parent()?;
    let is_launcher =
        script.file_name()? == LAUNCHER_SCRIPT_NAME && folder.file_name()? == LAUNCHER_FOLDER_NAME;
    is_launcher.then_some(folder)
}

// The folder of the `@openai/<package>` Node resolves from `from`: the first
// `node_modules/@openai/<package>` holding a `package.json` in `from` or a folder above it, a
// folder that is itself `node_modules` skipped, as Node's module paths skip it.
fn resolve_node_package(from: &Path, package: &str) -> Option<PathBuf> {
    from.ancestors()
        .filter(|folder| folder.file_name() != Some(NODE_MODULES_FOLDER_NAME.as_ref()))
        .map(|folder| {
            folder
                .join(NODE_MODULES_FOLDER_NAME)
                .join("@openai")
                .join(package)
        })
        .find(|candidate| {
            let manifest = candidate.join("package.json");
            is_native_command_path(&manifest) && manifest.is_file()
        })
}

// The package manager that installed the launcher package at `package_root`, as the launcher
// tells: Vite+ or pnpm when an install record above `package_root` or above `invoked_folder`, the
// script's folder as it was started, names this package; Bun by the variables npm sets or a
// launcher under Bun's global folder; npm otherwise. A record that cannot be read names nothing.
fn detect_package_manager(
    package_root: &Path,
    launcher_folder: &Path,
    invoked_folder: &Path,
    environment: &[(String, String)],
) -> PackageManager {
    for start in [package_root, invoked_folder] {
        let mut folders = start.ancestors().peekable();
        while let Some(folder) = folders.next() {
            let is_root = folders.peek().is_none();
            if !is_root && is_vite_plus_install(folder, package_root) {
                return PackageManager::VitePlus;
            }
            if is_pnpm_install(&folder.join(NODE_MODULES_FOLDER_NAME), package_root) {
                return PackageManager::Pnpm;
            }
        }
    }
    let variable = |name: &str| {
        PathRules::NATIVE
            .environment_value(environment, name)
            .unwrap_or("")
    };
    // `bun/` after a word boundary, as the launcher's `/\bbun\//` matches it.
    let user_agent = variable("npm_config_user_agent");
    let is_bun_user_agent = user_agent.match_indices("bun/").any(|(index, _)| {
        !user_agent[..index]
            .chars()
            .next_back()
            .is_some_and(|character| character.is_ascii_alphanumeric() || character == '_')
    });
    let launcher_text = launcher_folder.to_string_lossy();
    let is_bun_global = launcher_text.contains(".bun/install/global")
        || launcher_text.contains(".bun\\install\\global");
    if is_bun_user_agent || variable("npm_execpath").contains("bun") || is_bun_global {
        return PackageManager::Bun;
    }
    PackageManager::Npm
}

// Whether `node_modules` is a pnpm install folder whose `@openai/codex` is `package_root`.
fn is_pnpm_install(node_modules: &Path, package_root: &Path) -> bool {
    let manifest = node_modules.join(".modules.yaml");
    is_native_command_path(&manifest)
        && manifest.exists()
        && contains_launcher(node_modules, package_root)
}

/// Whether this installation's launcher resolves to the selected package.
pub(crate) fn contains_launcher(node_modules: &Path, package_root: &Path) -> bool {
    let launcher = node_modules.join("@openai").join(LAUNCHER_PACKAGE_NAME);
    is_native_command_path(&launcher)
        && real_path(&launcher).is_ok_and(|installed| installed == package_root)
}

/// Whether the active Vite+ record names this launcher package.
pub(crate) fn is_vite_plus_install(packages: &Path, package_root: &Path) -> bool {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct InstallRecord {
        name: String,
        // `null` reads as no install id, as the launcher reads it.
        #[serde(default)]
        install_id: Option<String>,
    }
    if packages.file_name() != Some("packages".as_ref()) {
        return false;
    }
    let manifest = packages.join("@openai").join("codex.json");
    if !is_native_command_path(&manifest) {
        return false;
    }
    let Ok(record) = FileSnapshot::read(&manifest, 64 * 1024, |_| Ok(())) else {
        return false;
    };
    let Ok(record) = serde_json::from_slice::<InstallRecord>(&record.bytes) else {
        return false;
    };
    if record.name != "@openai/codex" {
        return false;
    }
    let install_id = record.install_id.unwrap_or_default();
    if matches!(install_id.as_str(), "." | "..") || install_id.contains(['/', '\\', ':']) {
        return false;
    }
    let install = if install_id.starts_with('#') {
        packages
            .join("@openai")
            .join(format!("{LAUNCHER_PACKAGE_NAME}{install_id}"))
    } else {
        packages
            .join("@openai")
            .join(LAUNCHER_PACKAGE_NAME)
            .join(&install_id)
    };
    [
        install.join("lib").join(NODE_MODULES_FOLDER_NAME),
        install.join(NODE_MODULES_FOLDER_NAME),
    ]
    .iter()
    .any(|node_modules| contains_launcher(node_modules, package_root))
}
