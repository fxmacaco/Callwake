//! What is special about `roslyn-language-server`, the C# server of Microsoft.
//!
//! It loads the projects of a solution with MSBuild and keeps them. A new or deleted source file
//! only counts once its project was loaded again, which the server does if the project file was
//! changed, but not on its own.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::daemon::root::find_manifest;
use crate::daemon::sync::FileChangeType;

/// What the server has to do about a changed file to know it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    /// Nothing, or it only has to read the file.
    None,
    /// Load this project again.
    Reload(PathBuf),
    /// Start anew, because it does not notice this.
    Restart,
}

/// Returns what a change of the file at `path` means for a server that has loaded `root`.
pub fn effect_of(path: &Path, change: FileChangeType, root: &Path) -> Effect {
    let name = path.file_name().and_then(|name| name.to_str());
    let is_in_obj = path.components().any(|part| part.as_os_str() == "obj");
    let own_project = |start: Option<&Path>| {
        let dirs = start.into_iter().flat_map(Path::ancestors);
        let mut dirs = dirs.take_while(|dir| dir.starts_with(root));
        dirs.find_map(|dir| find_manifest(dir, "*.csproj"))
    };
    match path.extension().and_then(|extension| extension.to_str()) {
        // The libraries of a project, which `dotnet restore` has found.
        Some("json") if name == Some("project.assets.json") => {
            own_project(path.parent()).map_or(Effect::None, Effect::Reload)
        }
        // Builds write the rest.
        _ if is_in_obj => Effect::None,
        Some("cs") if change != FileChangeType::Changed => {
            own_project(path.parent()).map_or(Effect::None, Effect::Reload)
        }
        Some("csproj") if change == FileChangeType::Changed => Effect::Reload(path.to_path_buf()),
        Some("csproj" | "sln" | "slnx" | "props" | "targets") => Effect::Restart,
        Some("json") if name == Some("global.json") => Effect::Restart,
        _ => Effect::None,
    }
}

/// Reads from a message in the log of the server how long it took to load projects again, such as
/// `[LanguageServerProjectSystem] Completed (re)load of 1 project(s) in 00:00:01.2789283`. The
/// words depend on the language of the user.
pub fn reload_time(message: &str) -> Option<Duration> {
    if !message.contains("[LanguageServerProjectSystem]") {
        return None;
    }
    let time = message.split_whitespace().next_back()?;
    let [hours, minutes, seconds] = time.split(':').collect::<Vec<_>>().try_into().ok()?;
    let (hours, minutes): (u32, u32) = (hours.parse().ok()?, minutes.parse().ok()?);
    let seconds = seconds.parse().ok()?;
    let rest = Duration::try_from_secs_f64(seconds).ok()?;
    Some(Duration::from_secs(u64::from(hours * 60 + minutes) * 60) + rest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_end_of_a_reload_is_recognized_in_any_language() {
        let time = |message: &str| reload_time(message).map(|time| time.as_millis());
        let prefix = "[workspace/didChangeWatchedFiles] [LanguageServerProjectSystem]";
        for text in [
            "Completed (re)load of 1 project(s) in 00:01:01.2789283",
            "Carregamento de 1 projeto concluído em 00:01:01.2789283",
        ] {
            assert_eq!(time(&format!("{prefix} {text}")), Some(61_278));
            assert_eq!(time(text), None);
        }
        let other = "Successfully completed load of C:\\shop\\Shop.csproj";
        assert_eq!(time(&format!("{prefix} {other}")), None);
        assert_eq!(time(prefix), None);
    }

    #[test]
    fn changes_are_told_to_the_project_they_belong_to() {
        use FileChangeType::{Changed, Created, Deleted};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("app/deep")).unwrap();
        let project = root.join("app/App.csproj");
        std::fs::write(&project, "").unwrap();
        let effect = |path: &str, change| effect_of(&root.join(path), change, root);
        let reload = Effect::Reload(project);
        assert_eq!(effect("app/deep/New.cs", Created), reload);
        assert_eq!(effect("app/deep/Old.cs", Deleted), reload);
        assert_eq!(effect("app/App.csproj", Changed), reload);
        assert_eq!(effect("app/obj/project.assets.json", Changed), reload);
        assert_eq!(effect("app/deep/Old.cs", Changed), Effect::None);
        assert_eq!(effect("app/obj/Debug/App.g.cs", Created), Effect::None);
        assert_eq!(
            effect("app/obj/App.csproj.nuget.g.props", Changed),
            Effect::None
        );
        assert_eq!(effect("other/New.cs", Created), Effect::None);
        assert_eq!(effect("new/New.csproj", Created), Effect::Restart);
        assert_eq!(effect("Directory.Build.props", Changed), Effect::Restart);
        assert_eq!(effect("Shop.slnx", Changed), Effect::Restart);
    }
}
