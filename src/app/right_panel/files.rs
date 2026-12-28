use std::collections::HashSet;
use std::path::{Path, PathBuf};

use super::*;
use crate::md::file_links::strip_file_location;
use crate::ui::ActivationExt;

pub(super) const RIGHT_PANEL_ICON_SIZE: f32 = 20.0;
pub(super) const RIGHT_PANEL_FOLDER_ICON_SIZE: f32 = 16.0;
pub(super) const RIGHT_PANEL_FILE_ICON_SIZE: f32 = 13.0;
pub(super) const RIGHT_PANEL_TOGGLE_SIZE: f32 = 28.0;
const WORKING_TREE_LEADING_SIZE: f32 = 14.0;
const WORKING_TREE_FONT_SIZE: f32 = 14.0;

pub(super) fn file_menu_items(path: PathBuf) -> Vec<MenuItem> {
    let open_path = path.clone();
    vec![
        MenuItem::new(tr!("files.open_in_default_app"), move |_, cx| {
            crate::platform::open_with_default_app(&open_path, cx);
        }),
        MenuItem::new(crate::platform::reveal_label(), move |_, cx| {
            crate::platform::reveal_in_file_manager(&path, cx);
        }),
    ]
}

fn working_tree_file_menu_items(
    path: PathBuf,
    relative_path: String,
    raku: WeakEntity<Raku>,
) -> Vec<MenuItem> {
    let attach_path = relative_path.clone();
    let copy_path = path.clone();
    let mut items = vec![
        MenuItem::new(tr!("files.attach_as_context"), move |window, cx| {
            let _ = raku.update(cx, |raku, cx| {
                raku.attach_file_as_context(&attach_path, window, cx);
            });
        }),
        MenuItem::submenu(tr!("common.copy"), move |_| {
            let absolute_path = copy_path.to_string_lossy().into_owned();
            let relative_path = relative_path.clone();
            let filename = copy_path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            vec![
                MenuItem::new(tr!("files.absolute_path"), move |_, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(absolute_path.clone()));
                }),
                MenuItem::new(tr!("files.relative_path"), move |_, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(relative_path.clone()));
                }),
                MenuItem::new(tr!("files.filename"), move |_, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(filename.clone()));
                }),
            ]
        }),
        MenuItem::Separator,
    ];
    items.extend(file_menu_items(path));
    items
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(in crate::app) struct AttachmentFile {
    pub(super) path: PathBuf,
    pub(super) reference: Option<String>,
    pub(super) name: SharedString,
}

impl AttachmentFile {
    pub(in crate::app) fn for_preview(
        path: &Path,
        reference: Option<&str>,
        name: &str,
        is_dir: bool,
        is_image: bool,
    ) -> Option<Self> {
        let extension = Path::new(name)
            .extension()
            .and_then(|extension| extension.to_str())
            .map(str::to_ascii_lowercase);
        let is_pdf = super::super::artifacts::is_pdf_file(name);
        let is_text = super::editor::file_highlighter_language(name) != "text"
            || matches!(
                extension.as_deref(),
                Some("txt" | "text" | "log" | "csv" | "tsv" | "rst" | "adoc" | "asciidoc")
            )
            || extension.is_none();
        (!is_dir && !is_image && (is_text || is_pdf)).then(|| Self {
            path: path.to_owned(),
            reference: reference.map(str::to_owned),
            name: name.to_owned().into(),
        })
    }

    pub(super) fn editor_path(&self) -> String {
        // Keep attachment snapshots separate from editable workspace files.
        format!("attachment:{}", self.path.display())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(in crate::app) struct WorkingTreeEntry {
    pub(super) relative_path: String,
    pub(super) absolute_path: PathBuf,
    pub(super) name: String,
    pub(super) is_dir: bool,
    pub(super) file_icon: Option<&'static str>,
    pub(super) expanded: bool,
    pub(super) depth: usize,
}

pub(super) fn filtered_working_tree_entries(
    root: &Path,
    files: &[FileEntry],
    filter: &str,
    collapsed_paths: &HashSet<PathBuf>,
) -> Vec<WorkingTreeEntry> {
    let filter = filter.trim().to_lowercase();
    let mut paths = HashMap::new();
    for file in files {
        let path = file.path.trim_end_matches('/');
        if !path.to_lowercase().contains(&filter) {
            continue;
        }
        paths.insert(path.to_owned(), file.is_dir);
        let mut parent = path;
        while let Some((directory, _)) = parent.rsplit_once('/') {
            paths.insert(directory.to_owned(), true);
            parent = directory;
        }
    }

    let mut rows = paths
        .into_iter()
        .filter_map(|(relative_path, is_dir)| {
            let absolute_path = root.join(&relative_path);
            if absolute_path
                .ancestors()
                .skip(1)
                .any(|path| collapsed_paths.contains(path))
            {
                return None;
            }
            let components = relative_path.split('/').collect::<Vec<_>>();
            let name = components.last()?.to_string();
            // A component-wise key keeps each folder's descendants together and
            // directories before files, matching the unfiltered tree's ordering.
            let sort_key = components
                .iter()
                .enumerate()
                .map(|(index, name)| {
                    (
                        index + 1 == components.len() && !is_dir,
                        name.to_lowercase(),
                    )
                })
                .collect::<Vec<_>>();
            let entry = WorkingTreeEntry {
                depth: components.len() - 1,
                name: name.clone(),
                file_icon: (!is_dir).then(|| file_icon_for_name(&name)),
                expanded: is_dir && !collapsed_paths.contains(&absolute_path),
                relative_path,
                absolute_path,
                is_dir,
            };
            Some((sort_key, entry))
        })
        .collect::<Vec<_>>();
    rows.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
    rows.into_iter().map(|(_, entry)| entry).collect()
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum TranscriptLinkRoute {
    ProjectFile(String),
    Finder(PathBuf),
    External,
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn percent_decode_file_path(path: &str) -> String {
    let bytes = path.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && let (Some(high), Some(low)) = (
                bytes.get(index + 1).copied().and_then(hex_value),
                bytes.get(index + 2).copied().and_then(hex_value),
            )
        {
            decoded.push(high << 4 | low);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).unwrap_or_else(|_| path.to_owned())
}

/// Resolve Markdown destinations lexically. A newly generated file need not
/// be in the mention index yet. Never treat a URI or an anchor as a filename.
pub(in crate::app) fn markdown_workspace_file(target: &str) -> Option<PathBuf> {
    markdown_workspace_file_in(Path::new(""), target)
}

/// Like [`markdown_workspace_file`], for a document in `directory`, itself
/// relative to the workspace. `..` may leave the directory, not the workspace.
pub(in crate::app) fn markdown_workspace_file_in(
    directory: &Path,
    target: &str,
) -> Option<PathBuf> {
    // Stop at the first path separator before scanning a potentially large data URL.
    if target.split('/').next()?.contains(':') {
        return None;
    }
    let decoded = percent_decode_file_path(target.split(['?', '#']).next()?);
    if decoded.is_empty() {
        return None;
    }
    let mut relative = directory.to_path_buf();
    for component in Path::new(&decoded).components() {
        match component {
            std::path::Component::Normal(name) => relative.push(name),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir if relative.pop() => {}
            _ => return None,
        }
    }
    (!relative.as_os_str().is_empty()).then_some(relative)
}

fn markdown_file_link_path(target: &str) -> Option<PathBuf> {
    let target = strip_file_location(target.trim());
    if target
        .get(..5)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("file:"))
    {
        return url::Url::parse(target).ok()?.to_file_path().ok();
    }

    let path = PathBuf::from(percent_decode_file_path(target));
    path.is_absolute().then_some(path)
}

pub(super) fn normalized_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            component => normalized.push(component.as_os_str()),
        }
    }
    normalized
}

fn workspace_relative_file_path(workspace: &Path, target: &Path) -> Option<String> {
    fn relative(workspace: &Path, target: &Path) -> Option<String> {
        let relative = target.strip_prefix(workspace).ok()?;
        if relative.as_os_str().is_empty() {
            return None;
        }
        Some(relative.to_string_lossy().into_owned())
    }

    let workspace = normalized_path(workspace);
    let target = normalized_path(target);
    // These are daemon-host paths. Routing is intentionally lexical: probing
    // the desktop filesystem would reinterpret a remote workspace locally.
    relative(&workspace, &target)
}

pub(super) fn transcript_link_route(target: &str, workspace: Option<&Path>) -> TranscriptLinkRoute {
    if workspace.is_some()
        && let Some(path) = markdown_workspace_file(strip_file_location(target.trim()))
    {
        return TranscriptLinkRoute::ProjectFile(path.to_string_lossy().into_owned());
    }
    let Some(path) = markdown_file_link_path(target) else {
        return TranscriptLinkRoute::External;
    };
    let path = normalized_path(&path);
    if let Some(relative_path) =
        workspace.and_then(|workspace| workspace_relative_file_path(workspace, &path))
    {
        TranscriptLinkRoute::ProjectFile(relative_path)
    } else {
        TranscriptLinkRoute::Finder(path)
    }
}

/// Select from a compact, embedded subset of Material Icon Theme rather than
/// shipping its entire icon catalog. The SVG path is resolved once per entry
/// during the directory scan, not on every row paint.
pub(in crate::app) fn file_icon_for_path(path: &str) -> &'static str {
    let name = Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(path);
    file_icon_for_name(name)
}

pub(super) fn file_icon_for_name(name: &str) -> &'static str {
    let name = name.to_ascii_lowercase();
    let named_icon = if name.starts_with("readme") {
        Some("icons/file-types/readme.svg")
    } else if name.starts_with("license")
        || name.starts_with("licence")
        || name.starts_with("copying")
    {
        Some("icons/file-types/certificate.svg")
    } else if name.starts_with("dockerfile") || name.starts_with("compose.") {
        Some("icons/file-types/docker.svg")
    } else if name == "cmakelists.txt" || name.starts_with("cmake.") {
        Some("icons/file-types/cmake.svg")
    } else if name == "makefile" || name.starts_with("makefile.") || name == "justfile" {
        Some("icons/file-types/makefile.svg")
    } else if matches!(
        name.as_str(),
        "cargo.toml" | "cargo.lock" | "rust-toolchain.toml"
    ) {
        Some("icons/file-types/rust.svg")
    } else if matches!(name.as_str(), "go.mod" | "go.sum" | "go.work") {
        Some("icons/file-types/go.svg")
    } else if name == "pyproject.toml" || name == "pipfile" || name.starts_with("requirements") {
        Some("icons/file-types/python.svg")
    } else if matches!(name.as_str(), "bun.lock" | "bun.lockb" | "bunfig.toml") {
        Some("icons/file-types/bun.svg")
    } else if name.starts_with("pnpm-") || name == ".pnpmfile.cjs" {
        Some("icons/file-types/pnpm.svg")
    } else if name == "yarn.lock" || name.starts_with(".yarnrc") {
        Some("icons/file-types/yarn.svg")
    } else if name == "package.json" {
        Some("icons/file-types/nodejs.svg")
    } else if name == "package-lock.json" {
        Some("icons/file-types/npm.svg")
    } else if name.starts_with("tsconfig.") || name == "tsconfig.json" {
        Some("icons/file-types/typescript.svg")
    } else if name.starts_with("jsconfig.") || name == "jsconfig.json" {
        Some("icons/file-types/javascript.svg")
    } else if name == ".gitignore"
        || name == ".gitattributes"
        || name == ".gitmodules"
        || name == ".gitconfig"
    {
        Some("icons/file-types/git.svg")
    } else if name == ".editorconfig" {
        Some("icons/file-types/editorconfig.svg")
    } else if name.starts_with(".env") {
        Some("icons/file-types/settings.svg")
    } else if name.starts_with(".prettier") || name.starts_with("prettier.config.") {
        Some("icons/file-types/prettier.svg")
    } else if name.starts_with(".eslint") || name.starts_with("eslint.config.") {
        Some("icons/file-types/eslint.svg")
    } else if name.starts_with("biome.json") {
        Some("icons/file-types/biome.svg")
    } else if name.starts_with(".babel") || name.starts_with("babel.config.") {
        Some("icons/file-types/babel.svg")
    } else if name.starts_with(".stylelint") || name.starts_with("stylelint.config.") {
        Some("icons/file-types/stylelint.svg")
    } else if name.starts_with("vite.config.") {
        Some("icons/file-types/vite.svg")
    } else if name.starts_with("vitest.config.") || name.starts_with("vitest.workspace.") {
        Some("icons/file-types/vitest.svg")
    } else if name.starts_with("webpack.") {
        Some("icons/file-types/webpack.svg")
    } else if name.starts_with("rollup.config.") {
        Some("icons/file-types/rollup.svg")
    } else if name.starts_with("next.config.") {
        Some("icons/file-types/next.svg")
    } else if name == "next-env.d.ts" {
        Some("icons/file-types/next.svg")
    } else if name.starts_with("nuxt.config.") || name == ".nuxtrc" {
        Some("icons/file-types/nuxt.svg")
    } else if name.starts_with("astro.config.") {
        Some("icons/file-types/astro.svg")
    } else if name == "angular.json" || name.ends_with(".component.ts") {
        Some("icons/file-types/angular.svg")
    } else if name == "nest-cli.json" {
        Some("icons/file-types/nest.svg")
    } else if name.starts_with("tailwind.config.") {
        Some("icons/file-types/tailwindcss.svg")
    } else if name.starts_with("svelte.config.") {
        Some("icons/file-types/svelte.svg")
    } else if name.starts_with("vue.config.") {
        Some("icons/file-types/vue.svg")
    } else if name == "firebase.json" || name == ".firebaserc" {
        Some("icons/file-types/firebase.svg")
    } else if name == "supabase.toml" {
        Some("icons/file-types/supabase.svg")
    } else if name.starts_with("prisma.config.") {
        Some("icons/file-types/prisma.svg")
    } else if name == "turbo.json" {
        Some("icons/file-types/turborepo.svg")
    } else if name.starts_with("deno.json") || name == "deno.lock" {
        Some("icons/file-types/deno.svg")
    } else if name == ".gitlab-ci.yml" || name == ".gitlab-ci.yaml" {
        Some("icons/file-types/gitlab.svg")
    } else if name == "kustomization.yaml" || name == "kustomization.yml" {
        Some("icons/file-types/kubernetes.svg")
    } else if name == "chart.yaml" || name == "values.yaml" {
        Some("icons/file-types/helm.svg")
    } else if name == "nginx.conf" {
        Some("icons/file-types/nginx.svg")
    } else if name == ".nvmrc" || name == ".node-version" {
        Some("icons/file-types/nodejs.svg")
    } else if name == "build.gradle"
        || name == "settings.gradle"
        || name == "gradlew"
        || name == "gradlew.bat"
    {
        Some("icons/file-types/gradle.svg")
    } else if name.contains(".stories.") || name.contains(".story.") {
        Some("icons/file-types/storybook.svg")
    } else if name == "gemfile" || name == "gemfile.lock" {
        Some("icons/file-types/ruby.svg")
    } else if name == "pom.xml" {
        Some("icons/file-types/java.svg")
    } else {
        None
    };
    if let Some(icon) = named_icon {
        return icon;
    }

    let extension = Path::new(&name)
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or("");
    match extension {
        "rs" => "icons/file-types/rust.svg",
        "js" | "mjs" | "cjs" => "icons/file-types/javascript.svg",
        "ts" | "mts" | "cts" => "icons/file-types/typescript.svg",
        "jsx" | "tsx" => "icons/file-types/react.svg",
        "py" | "pyi" | "pyw" => "icons/file-types/python.svg",
        "go" => "icons/file-types/go.svg",
        "c" | "h" | "m" => "icons/file-types/c.svg",
        "cc" | "cpp" | "cxx" | "hh" | "hpp" | "hxx" | "mm" => "icons/file-types/cpp.svg",
        "cs" => "icons/file-types/csharp.svg",
        "swift" => "icons/file-types/swift.svg",
        "kt" | "kts" => "icons/file-types/kotlin.svg",
        "java" | "class" => "icons/file-types/java.svg",
        "rb" => "icons/file-types/ruby.svg",
        "php" => "icons/file-types/php.svg",
        "html" | "htm" => "icons/file-types/html.svg",
        "css" | "less" => "icons/file-types/css.svg",
        "scss" | "sass" => "icons/file-types/sass.svg",
        "json" | "jsonc" | "jsonl" => "icons/file-types/json.svg",
        "yaml" | "yml" => "icons/file-types/yaml.svg",
        "toml" | "ini" | "cfg" | "conf" | "config" => "icons/file-types/settings.svg",
        "xml" | "xsl" | "plist" => "icons/file-types/xml.svg",
        "md" | "mdx" | "markdown" => "icons/file-types/markdown.svg",
        "sh" | "bash" | "zsh" | "fish" => "icons/file-types/console.svg",
        "ps1" | "psm1" => "icons/file-types/powershell.svg",
        "sql" | "db" | "sqlite" | "sqlite3" | "csv" | "tsv" | "xls" | "xlsx" => {
            "icons/file-types/database.svg"
        }
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "avif" | "ico" | "tif" | "tiff" | "bmp"
        | "pnm" | "pbm" | "pgm" | "ppm" | "tga" | "dds" | "hdr" | "exr" | "qoi" | "ff" => {
            "icons/file-types/image.svg"
        }
        "svg" => "icons/file-types/svg.svg",
        "pdf" => "icons/file-types/pdf.svg",
        "mp3" | "wav" | "flac" | "ogg" | "m4a" => "icons/file-types/audio.svg",
        "mp4" | "mov" | "avi" | "webm" | "mkv" => "icons/file-types/video.svg",
        "zip" | "gz" | "tgz" | "bz2" | "xz" | "7z" | "rar" | "tar" | "jar" => {
            "icons/file-types/zip.svg"
        }
        "wasm" | "wat" => "icons/file-types/webassembly.svg",
        "svelte" => "icons/file-types/svelte.svg",
        "vue" => "icons/file-types/vue.svg",
        "tf" | "tfvars" => "icons/file-types/terraform.svg",
        "graphql" | "gql" => "icons/file-types/graphql.svg",
        "lua" => "icons/file-types/lua.svg",
        "dart" => "icons/file-types/dart.svg",
        "astro" => "icons/file-types/astro.svg",
        "coffee" | "cson" => "icons/file-types/coffee.svg",
        "cr" => "icons/file-types/crystal.svg",
        "ex" | "exs" => "icons/file-types/elixir.svg",
        "elm" => "icons/file-types/elm.svg",
        "erl" | "hrl" => "icons/file-types/erlang.svg",
        "clj" | "cljs" | "cljc" | "edn" => "icons/file-types/clojure.svg",
        "hs" | "lhs" => "icons/file-types/haskell.svg",
        "hx" | "hxml" => "icons/file-types/haxe.svg",
        "jinja" | "jinja2" | "j2" => "icons/file-types/jinja.svg",
        "jl" => "icons/file-types/julia.svg",
        "ml" | "mli" => "icons/file-types/ocaml.svg",
        "pl" | "pm" => "icons/file-types/perl.svg",
        "prisma" => "icons/file-types/prisma.svg",
        "pug" | "jade" => "icons/file-types/pug.svg",
        "scala" | "sbt" | "sc" => "icons/file-types/scala.svg",
        "sol" => "icons/file-types/solidity.svg",
        "tex" | "sty" | "cls" => "icons/file-types/tex.svg",
        "xaml" => "icons/file-types/xaml.svg",
        "zig" => "icons/file-types/zig.svg",
        "nix" => "icons/file-types/nix.svg",
        "proto" => "icons/file-types/proto.svg",
        "diff" | "patch" => "icons/file-types/diff.svg",
        "exe" | "dll" | "so" | "dylib" => "icons/file-types/exe.svg",
        "lock" => "icons/file-types/lock.svg",
        _ => "icons/file-types/file.svg",
    }
}

#[cfg(test)]
pub(super) fn visible_working_tree_entries(
    root: &Path,
    expanded_paths: &HashSet<PathBuf>,
) -> Vec<WorkingTreeEntry> {
    fn visit(
        directory: &Path,
        relative_directory: &Path,
        depth: usize,
        expanded_paths: &HashSet<PathBuf>,
        entries: &mut Vec<WorkingTreeEntry>,
    ) {
        let Ok(read_dir) = std::fs::read_dir(directory) else {
            return;
        };
        let mut children = read_dir
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name == ".git" {
                    return None;
                }
                let is_dir = entry.file_type().ok()?.is_dir();
                Some((entry.path(), name, is_dir))
            })
            .collect::<Vec<_>>();
        children.sort_by_key(|(_, name, is_dir)| (!*is_dir, name.to_lowercase()));

        for (absolute_path, name, is_dir) in children {
            let relative_path = relative_directory.join(&name);
            let expanded = is_dir && expanded_paths.contains(&absolute_path);
            let file_icon = (!is_dir).then(|| file_icon_for_name(&name));
            entries.push(WorkingTreeEntry {
                relative_path: relative_path.to_string_lossy().into_owned(),
                absolute_path: absolute_path.clone(),
                name,
                is_dir,
                file_icon,
                expanded,
                depth,
            });
            if expanded {
                visit(
                    &absolute_path,
                    &relative_path,
                    depth + 1,
                    expanded_paths,
                    entries,
                );
            }
        }
    }

    let mut entries = Vec::new();
    visit(root, Path::new(""), 0, expanded_paths, &mut entries);
    entries
}

pub(super) fn split_breadcrumb_path(path: &str) -> (Option<String>, String) {
    match path.rsplit_once('/') {
        Some((parent, name)) if !parent.is_empty() && !name.is_empty() => {
            let formatted = parent
                .split('/')
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" / ");
            if formatted.is_empty() {
                (None, name.to_owned())
            } else {
                (Some(formatted), name.to_owned())
            }
        }
        Some((_, name)) if !name.is_empty() => (None, name.to_owned()),
        _ => (None, path.to_owned()),
    }
}

impl RightPanel {
    pub(super) fn open_right_panel_file(
        &mut self,
        relative_path: String,
        host: &RightPanelHostContext,
        cx: &mut Context<Self>,
    ) -> RightPanelEffects {
        let mut effects = RightPanelEffects::default();
        self.merge_initial_file_editor_width(&mut effects);
        let Some(active) = self.active_surface else {
            return self.open_surface(RightPanelSurface::File(relative_path), host, cx);
        };
        match self.surfaces.get(active).cloned() {
            Some(RightPanelSurface::Files) => {
                let dirty_file_would_be_replaced =
                    self.files_selected_path
                        .as_deref()
                        .is_some_and(|current_path| {
                            current_path != relative_path && self.file_is_dirty(current_path)
                        });
                if dirty_file_would_be_replaced {
                    return self.open_surface(RightPanelSurface::File(relative_path), host, cx);
                }

                let previous = self.files_selected_path.replace(relative_path);
                if let Some(previous) = previous {
                    self.release_unreferenced_file_webview(&previous);
                }
                effects.visible = Some(true);
                cx.notify();
                effects
            }
            Some(RightPanelSurface::File(current_path)) => {
                if current_path == relative_path {
                    return effects;
                }
                if self.file_is_dirty(&current_path) {
                    return self.open_surface(RightPanelSurface::File(relative_path), host, cx);
                }

                let requested = RightPanelSurface::File(relative_path);
                if let Some(existing) = reusable_surface_index(&self.surfaces, &requested) {
                    self.surfaces.remove(active);
                    let existing = if existing > active {
                        existing - 1
                    } else {
                        existing
                    };
                    self.active_surface = Some(existing);
                    self.reveal_tab(existing);
                } else {
                    self.surfaces[active] = requested;
                    self.reveal_tab(active);
                }
                self.release_unreferenced_file_webview(&current_path);
                effects.visible = Some(true);
                cx.notify();
                effects
            }
            _ => self.open_surface(RightPanelSurface::File(relative_path), host, cx),
        }
    }

    /// A previewed workspace file was deleted outside Raku. Return everything
    /// showing it to the default view: the Files surface drops its selection
    /// (back to its empty state), a dedicated tab becomes the Files surface or
    /// closes if one is already open, and the stale editor is discarded so a
    /// recreated file is read afresh.
    pub(super) fn close_deleted_right_panel_file(
        &mut self,
        relative_path: &str,
        cx: &mut Context<Self>,
    ) -> RightPanelEffects {
        let mut effects = RightPanelEffects::default();
        if self.files_selected_path.as_deref() == Some(relative_path) {
            self.files_selected_path = None;
        }
        let tab_indices = self
            .surfaces
            .iter()
            .enumerate()
            .filter(
                |(_, surface)| matches!(surface, RightPanelSurface::File(path) if path == relative_path),
            )
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        // From the back, so closing a tab never shifts one still to visit.
        for index in tab_indices.into_iter().rev() {
            if self.surfaces.contains(&RightPanelSurface::Files) {
                let close_effects = self.close_surface(index, cx);
                effects.merge(close_effects);
            } else {
                self.surfaces[index] = RightPanelSurface::Files;
            }
        }
        self.release_unreferenced_file_webview(relative_path);
        self.file_editors.remove(relative_path);
        effects.toast = Some(tr!("files.file_deleted", path = relative_path));
        cx.notify();
        effects
    }

    pub(super) fn render_files(
        &mut self,
        selected_path: Option<String>,
        panel_width: f32,
        host: &RightPanelHostContext,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let tree_width = self
            .file_tree_visible
            .then(|| fitted_file_tree_width(panel_width, self.file_tree_width));
        let pane_width = panel_width - tree_width.unwrap_or_default();
        let tree = tree_width.map(|width| {
            self.render_file_tree(
                selected_path.as_deref(),
                width,
                host.has_selected_project,
                cx,
            )
        });
        let editor = if let Some(path) = selected_path {
            self.render_right_panel_file(path, None, pane_width, host, window, cx)
        } else {
            let theme = Theme::current(cx);
            let empty_state = div()
                .px(px(14.0))
                .py(px(10.0))
                .rounded(px(10.0))
                .border_1()
                .border_color(gpui::transparent_black())
                .flex()
                .flex_col()
                .items_center()
                .child(icon("icons/folder.svg", 24.0, theme.text_tertiary))
                .child(
                    div()
                        .mt(px(10.0))
                        .text_size(sp(14.0))
                        .text_color(theme.text)
                        .child(tr!("files.open_files_appear_here")),
                );
            // The icon and title double as the way to the session's folder —
            // the project, or the scratch folder a "No project" task works in.
            let empty_state: AnyElement = match host.workspace_path.clone() {
                Some(folder) => {
                    let focus = self.control_focus("files-empty-reveal-folder", cx);
                    let key_folder = folder.clone();
                    empty_state
                        .id("files-empty-reveal-folder")
                        .track_focus(&focus)
                        .tab_index(0)
                        .cursor_pointer()
                        .hover(|style| style.bg(theme.overlay))
                        .focus_ring(theme)
                        .tooltip(Tooltip::text(crate::platform::reveal_label()))
                        .on_click(cx.listener(move |_, _, _, cx| {
                            crate::platform::reveal_in_file_manager(&folder, cx);
                        }))
                        .on_key_down(cx.listener(move |_, event: &KeyDownEvent, _, cx| {
                            if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                                crate::platform::reveal_in_file_manager(&key_folder, cx);
                                cx.stop_propagation();
                            }
                        }))
                        .into_any_element()
                }
                None => empty_state.into_any_element(),
            };
            div()
                .flex_1()
                .min_h_0()
                .min_w_0()
                .flex()
                .flex_col()
                .child(
                    Self::file_header(None, pane_width, theme)
                        .child(self.render_file_tree_toggle(cx)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .min_w_0()
                        .px(px(24.0))
                        .pb(px(32.0))
                        .flex()
                        .flex_col()
                        .items_center()
                        .justify_center()
                        .text_center()
                        .child(empty_state),
                )
        };

        div()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .flex()
            .child(editor)
            .children(tree)
    }

    pub(super) fn file_header(display_path: Option<String>, pane_width: f32, theme: Theme) -> Div {
        // Reserve space for four buttons, five gaps, padding and a short title.
        let compact = pane_width
            < 4.0 * RIGHT_PANEL_TOGGLE_SIZE + 5.0 * 8.0 + 32.0 + RIGHT_PANEL_ICON_SIZE + 32.0;
        let show_folder_icon = !compact && display_path.is_none();
        let path_element: AnyElement = match display_path {
            Some(path) => {
                let (parent_dirs, file_name) = split_breadcrumb_path(&path);
                let mut container = div()
                    .min_w_0()
                    .flex_1()
                    .flex()
                    .items_center()
                    .overflow_hidden()
                    .text_size(sp(SMALL_UI_FONT_SIZE));
                if let Some(parent_dirs) = parent_dirs {
                    container = container
                        .child(
                            div()
                                .min_w_0()
                                .flex_shrink(1.0)
                                .truncate()
                                .text_color(theme.text_tertiary)
                                .child(parent_dirs),
                        )
                        .child(
                            div()
                                .flex_none()
                                .text_color(theme.text_tertiary)
                                .child(" / "),
                        )
                        .child(div().flex_none().text_color(theme.text).child(file_name));
                } else {
                    container = container.child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_color(theme.text)
                            .child(file_name),
                    );
                }
                container.into_any_element()
            }
            None => div()
                .min_w_0()
                .flex_1()
                .truncate()
                .text_size(sp(SMALL_UI_FONT_SIZE))
                .text_color(theme.text_secondary)
                .child("/")
                .into_any_element(),
        };
        div()
            .h(px(42.0))
            .flex_none()
            .px(px(if compact { 4.0 } else { 16.0 }))
            .flex()
            .items_center()
            .gap(px(if compact { 0.0 } else { 8.0 }))
            .border_b_1()
            .border_color(theme.border)
            .when(show_folder_icon, |header| {
                header.child(icon(
                    "icons/folder.svg",
                    RIGHT_PANEL_FOLDER_ICON_SIZE,
                    theme.text_tertiary,
                ))
            })
            .child(path_element)
    }

    pub(super) fn file_header_button(
        id: impl Into<gpui::ElementId>,
        theme: Theme,
    ) -> Stateful<Div> {
        div()
            .id(id)
            .size(px(RIGHT_PANEL_TOGGLE_SIZE))
            .flex_none()
            .rounded(px(7.0))
            .flex()
            .items_center()
            .justify_center()
            .cursor_default()
            .hover(|style| style.bg(theme.overlay))
            .active(|style| style.bg(theme.overlay_strong))
            .focus_ring(theme)
    }

    pub(super) fn render_file_tree_toggle(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let theme = Theme::current(cx);
        let focus = self.control_focus("file-tree-toggle", cx);
        let label = if self.file_tree_visible {
            tr!("command_palette.hide_sidebar")
        } else {
            tr!("command_palette.show_sidebar")
        };
        Self::file_header_button("file-tree-toggle", theme)
            .track_focus(&focus)
            .tab_index(0)
            .when(self.file_tree_visible, |button| {
                button.bg(theme.overlay_strong)
            })
            .child(icon("icons/list.svg", RIGHT_PANEL_ICON_SIZE, theme.text))
            .tooltip(Tooltip::text(label))
            .on_activation(cx, |this, _, cx| {
                this.file_tree_visible = !this.file_tree_visible;
                cx.notify();
            })
    }

    fn render_file_tree(
        &self,
        selected_path: Option<&str>,
        width: f32,
        has_selected_project: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = Theme::current(cx);
        div()
            .w(px(width))
            .min_w(px(FILE_TREE_MIN_WIDTH))
            .h_full()
            .flex_none()
            .flex()
            .flex_col()
            .relative()
            .border_l_1()
            .border_color(theme.border_strong)
            .child(self.render_right_panel_working_tree(selected_path, has_selected_project, cx))
            .child(self.render_resize_handle(
                "right-panel-file-tree-resize-handle",
                PanelResizeTarget::FileTree,
                cx,
            ))
    }

    fn render_right_panel_working_tree(
        &self,
        selected_path: Option<&str>,
        has_selected_project: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = Theme::current(cx);
        if !has_selected_project {
            return self.render_empty_message(
                tr!("files.no_project_open"),
                tr!("files.no_project_open_description"),
                cx,
            );
        }
        let entity = cx.entity().downgrade();
        let selected_path = selected_path.map(str::to_owned);
        let filter_focus = self.files_filter.focus_handle(cx);
        let filtering = !self.files_filter.read(cx).content().trim().is_empty();
        let empty_message = filtering
            .then(|| match &self.filtered_working_tree {
                None => Some(tr!("files.loading")),
                Some(entries) if entries.is_empty() => Some(tr!("files.no_matching_files")),
                Some(_) => None,
            })
            .flatten();

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(
                div()
                    .h(px(42.0))
                    .flex_none()
                    .px(px(8.0))
                    .flex()
                    .items_center()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        TextField::new("right-panel-files-filter", self.files_filter.clone())
                            .track_focus(&filter_focus)
                            .tab_index(0)
                            .icon("icons/search.svg", 13.0)
                            .w_full(),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .relative()
                    .child(bounce(
                        &self.files_list_state,
                        &self.files_scrollbar,
                        list(self.files_list_state.clone(), move |index, _window, cx| {
                            entity
                                .upgrade()
                                .map(|entity| {
                                    entity.update(cx, |this, cx| {
                                        this.render_working_tree_row(
                                            index,
                                            selected_path.as_deref(),
                                            cx,
                                        )
                                    })
                                })
                                .unwrap_or_else(|| div().into_any_element())
                        })
                        .size_full()
                        .py(px(6.0)),
                    ))
                    .when_some(empty_message, |element, message| {
                        element.child(
                            div()
                                .absolute()
                                .inset_0()
                                .px(px(12.0))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_center()
                                .text_size(sp(SMALL_UI_FONT_SIZE))
                                .text_color(theme.text_tertiary)
                                .child(message),
                        )
                    })
                    .child(scrollbar::vertical(
                        &self.files_list_state,
                        &self.files_scrollbar,
                    )),
            )
    }

    fn render_working_tree_row(
        &self,
        index: usize,
        selected_path: Option<&str>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let filtering = !self.files_filter.read(cx).content().trim().is_empty();
        let entries = if filtering {
            self.filtered_working_tree.as_deref().unwrap_or_default()
        } else {
            &self.working_tree
        };
        let Some(entry) = entries.get(index).cloned() else {
            return div().into_any_element();
        };
        let theme = Theme::current(cx);
        let relative_path = entry.relative_path;
        let absolute_path = entry.absolute_path;
        let selected = selected_path == Some(relative_path.as_str());
        let row = div()
            .id(SharedString::from(format!(
                "right-panel-file-{relative_path}"
            )))
            .w_full()
            .h(px(30.0))
            .pl(px(8.0 + entry.depth as f32 * 16.0))
            .pr(px(8.0))
            .rounded(px(6.0))
            .flex()
            .items_center()
            .gap(px(8.0))
            .cursor_default()
            .when(selected, |element| element.bg(theme.overlay_strong))
            .hover(|element| element.bg(theme.overlay))
            .on_key_down(cx.listener(move |this, event: &KeyDownEvent, window, cx| {
                this.navigate_file_tree(index, event, window, cx);
            }))
            // Directories and files share one leading column: a chevron for a
            // directory, the file-type icon for a file.
            .child(
                div()
                    .size(px(WORKING_TREE_LEADING_SIZE))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .map(|slot| match entry.file_icon {
                        Some(file_icon_path) if !entry.is_dir => {
                            slot.child(file_icon(file_icon_path, WORKING_TREE_LEADING_SIZE))
                        }
                        _ => slot.child(icon(
                            if entry.expanded {
                                "icons/chevron-down.svg"
                            } else {
                                "icons/chevron-right.svg"
                            },
                            12.0,
                            theme.text_tertiary,
                        )),
                    }),
            )
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .truncate()
                    .text_size(sp(WORKING_TREE_FONT_SIZE))
                    .text_color(theme.text)
                    .child(entry.name),
            );
        // List rows lay out as roots and shrink to their content, so the
        // full-width wrapper gives the hover and selection fill the whole
        // row inside the panel gutter.
        let row: AnyElement = if entry.is_dir {
            let focus = self.control_focus(format!("right-panel-directory-{relative_path}"), cx);
            let keyboard_path = absolute_path.clone();
            row.track_focus(&focus)
                .tab_index(0)
                .focus_ring(theme)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.toggle_directory(&absolute_path, cx);
                }))
                .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                    if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                        this.toggle_directory(&keyboard_path, cx);
                        cx.stop_propagation();
                    }
                }))
                .into_any_element()
        } else {
            let menu_id =
                SharedString::from(format!("right-panel-file-menu-{}", absolute_path.display()));
            let menu = self.menu_handle(menu_id.clone(), cx);
            let keyboard_menu = menu.clone();
            let keyboard_path = relative_path.clone();
            let menu_relative_path = relative_path.clone();
            let raku = self.raku.clone();
            let row = row
                .track_focus(menu.trigger_focus_handle())
                .tab_index(0)
                .focus_ring(theme)
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(host) = this.host_context(cx) {
                        let effects = this.open_right_panel_file(relative_path.clone(), &host, cx);
                        this.emit_effects(effects, cx);
                    }
                }))
                .on_key_down(cx.listener(move |this, event: &KeyDownEvent, window, cx| {
                    let key = event.keystroke.key.as_str();
                    if matches!(key, "enter" | "space") {
                        if let Some(host) = this.host_context(cx) {
                            let effects =
                                this.open_right_panel_file(keyboard_path.clone(), &host, cx);
                            this.emit_effects(effects, cx);
                        }
                        cx.stop_propagation();
                    } else if key == "f10" && event.keystroke.modifiers.shift {
                        keyboard_menu.open_context_menu(window, cx);
                        cx.stop_propagation();
                    }
                }));
            context_menu(row, menu_id, &menu, move |_| {
                working_tree_file_menu_items(
                    absolute_path.clone(),
                    menu_relative_path.clone(),
                    raku.clone(),
                )
            })
        };
        div().w_full().px(px(8.0)).child(row).into_any_element()
    }

    fn navigate_file_tree(
        &self,
        index: usize,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let filtering = !self.files_filter.read(cx).content().trim().is_empty();
        let entries = if filtering {
            self.filtered_working_tree.as_deref().unwrap_or_default()
        } else {
            &self.working_tree
        };
        let last = entries.len().saturating_sub(1);
        let target = match event.keystroke.key.as_str() {
            "up" => index.saturating_sub(1),
            "down" => (index + 1).min(last),
            "home" => 0,
            "end" => last,
            _ => return,
        };
        let Some(entry) = entries.get(target) else {
            return;
        };
        let focus = if entry.is_dir {
            self.control_focus(format!("right-panel-directory-{}", entry.relative_path), cx)
        } else {
            let menu_id = SharedString::from(format!(
                "right-panel-file-menu-{}",
                entry.absolute_path.display()
            ));
            self.menu_handle(menu_id, cx).trigger_focus_handle().clone()
        };
        self.files_list_state.scroll_to_reveal_item(target);
        window.defer(cx, move |window, cx| focus.focus(window, cx));
        cx.stop_propagation();
        cx.notify();
    }

    pub(super) fn reset_files_list(&self, count: usize) {
        let scroll = self.files_list_state.logical_scroll_top();
        self.files_list_state
            .reset_with_uniform_height(count, px(30.0));
        self.files_list_state.scroll_to(scroll);
    }

    fn toggle_directory(&mut self, path: &Path, cx: &mut Context<Self>) {
        if self.files_filter.read(cx).content().trim().is_empty() {
            if !self.expanded_paths.remove(path) {
                self.expanded_paths.insert(path.to_owned());
            }
            if let Some(host) = self.host_context(cx) {
                let effects = self.refresh_working_tree(&host, cx);
                self.emit_effects(effects, cx);
            }
        } else {
            if !self.files_filter_collapsed_paths.remove(path) {
                self.files_filter_collapsed_paths.insert(path.to_owned());
            }
            if let Some(host) = self.host_context(cx) {
                let effects = self.sync_files_filter(&host, cx);
                self.emit_effects(effects, cx);
            }
        }
        cx.notify();
    }

    /// Flips one pasted text attachment between rendered markdown (the
    /// default) and the snippet's plain text.
    fn toggle_pasted_text_plain(&mut self, id: Uuid, cx: &mut Context<Self>) {
        if !self.pasted_text_plain.remove(&id) {
            self.pasted_text_plain.insert(id);
            self.file_preview_selection.clear();
        }
        cx.notify();
    }

    /// A pasted text attachment: a header naming it with a toggle, over either
    /// the snippet rendered as markdown (the default) or the snippet exactly
    /// as it was pasted. Both read only the in-memory text the chip carries.
    pub(super) fn render_pasted_text(
        &mut self,
        id: Uuid,
        name: &SharedString,
        text: &SharedString,
        host: &RightPanelHostContext,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = Theme::current(cx);
        let plain = self.pasted_text_plain.contains(&id);
        let body = if plain {
            self.render_pasted_plain_text(id, text, host.code_font_size, window, cx)
        } else {
            self.render_file_markdown_preview(
                &super::editor::pasted_text_preview_key(id),
                name,
                super::editor::MarkdownPreviewSource::Text(text),
                host,
                cx,
            )
        };
        let (icon_path, label) = if plain {
            ("icons/eye.svg", tr!("files.render_markdown"))
        } else {
            ("icons/file.svg", tr!("files.view_plain_text"))
        };
        let focus = self.control_focus("pasted-text-view-toggle", cx);
        let toggle = Self::file_header_button("pasted-text-view-toggle", theme)
            .track_focus(&focus)
            .tab_index(0)
            .child(icon(icon_path, RIGHT_PANEL_ICON_SIZE, theme.text_tertiary))
            .tooltip(move |window, cx| Tooltip::new(label.clone()).build(window, cx))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.toggle_pasted_text_plain(id, cx);
            }))
            .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                    this.toggle_pasted_text_plain(id, cx);
                    cx.stop_propagation();
                }
            }));

        div()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .flex()
            .flex_col()
            .child(
                div()
                    .h(px(42.0))
                    .flex_none()
                    .px(px(16.0))
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .border_b_1()
                    .border_color(theme.border)
                    .child(file_icon("icons/file.svg", RIGHT_PANEL_ICON_SIZE))
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .truncate()
                            .text_size(sp(SMALL_UI_FONT_SIZE))
                            .text_color(theme.text_secondary)
                            .child(name.clone()),
                    )
                    .child(toggle),
            )
            .child(body)
    }

    /// The snippet exactly as it was pasted, in the editor's mono metrics with
    /// the panel's overlay scrollbar. The viewer is created once per
    /// attachment and reused, so returning to plain text keeps the reader's
    /// scroll position and selection.
    fn render_pasted_plain_text(
        &mut self,
        id: Uuid,
        text: &SharedString,
        code_font_size: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = Theme::current(cx);
        if !self.pasted_text_views.contains_key(&id) {
            let state = cx.new(|cx| {
                let mut input = TextInput::new(window, cx).multi_line().read_only(true);
                input.set_content(text.clone(), cx);
                input
            });
            self.pasted_text_views.insert(id, state);
        }
        let view = self
            .pasted_text_views
            .get(&id)
            .expect("the viewer was just ensured")
            .clone();
        let code = crate::md::code_theme::CodeTheme::from_theme(&theme);
        let line_height = (code_font_size * 1.5).round();
        let scroll = self.pasted_text_scroll.clone();
        div()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .relative()
            .bg(code.background())
            .text_color(code.foreground())
            .font_family(crate::theme::Fonts::code_family(cx))
            .text_size(px(code_font_size))
            .line_height(px(line_height))
            .child(bounce(
                &scroll,
                &self.pasted_text_scrollbar,
                div()
                    .id("pasted-text-view")
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&scroll)
                    .child(div().px(px(14.0)).py(px(10.0)).child(view)),
            ))
            .child(scrollbar::vertical(&scroll, &self.pasted_text_scrollbar))
    }

    /// Re-reads whichever workspace surface is on screen.
    pub(super) fn refresh_workspace_surfaces(
        &mut self,
        host: &RightPanelHostContext,
        cx: &mut Context<Self>,
    ) -> RightPanelEffects {
        match self.active_surface() {
            Some(RightPanelSurface::Diff) => {
                self.refresh_right_panel_diff(host, cx);
                RightPanelEffects::default()
            }
            Some(RightPanelSurface::Files | RightPanelSurface::File(_)) => {
                self.refresh_working_tree(host, cx)
            }
            _ => RightPanelEffects::default(),
        }
    }

    pub(super) fn sync_files_filter(
        &mut self,
        host: &RightPanelHostContext,
        cx: &mut Context<Self>,
    ) -> RightPanelEffects {
        let mut effects = RightPanelEffects::default();
        self.files_filter_generation = self.files_filter_generation.wrapping_add(1);
        let generation = self.files_filter_generation;
        let filter = self.files_filter.read(cx).content().trim().to_owned();
        if filter.is_empty() {
            self.filtered_working_tree = None;
            self.reset_files_list(self.working_tree.len());
            return effects;
        }
        let Some(root) = host.workspace_path.clone() else {
            self.filtered_working_tree = Some(Vec::new());
            self.reset_files_list(0);
            return effects;
        };
        if host.mention_file_index_path.as_ref() != Some(&root) || host.mention_file_index_loading {
            self.filtered_working_tree = None;
            self.reset_files_list(0);
            effects.refresh_composer_sources = true;
            return effects;
        }
        let files = host.mention_file_index.clone();
        let collapsed = self.files_filter_collapsed_paths.clone();
        cx.spawn(async move |panel, cx| {
            let entries = cx
                .background_executor()
                .spawn({
                    let root = root.clone();
                    async move { filtered_working_tree_entries(&root, &files, &filter, &collapsed) }
                })
                .await;
            panel
                .update(cx, |panel, cx| {
                    let workspace_matches = panel
                        .host_context(cx)
                        .and_then(|host| host.workspace_path)
                        .is_some_and(|path| path == root);
                    if panel.files_filter_generation == generation && workspace_matches {
                        panel.reset_files_list(entries.len());
                        panel.filtered_working_tree = Some(entries);
                        cx.notify();
                    }
                })
                .ok();
        })
        .detach();
        effects
    }

    /// Re-walks the project's working tree.
    ///
    /// `read_dir` plus a `stat` per entry, recursively over expanded
    /// directories — filesystem I/O, so it runs on the background executor and
    /// the panel keeps drawing the previous listing until the result lands.
    /// Called when the tree's inputs change, never from a frame.
    pub(super) fn refresh_working_tree(
        &mut self,
        host: &RightPanelHostContext,
        cx: &mut Context<Self>,
    ) -> RightPanelEffects {
        let effects = self.sync_files_filter(host, cx);
        let Some(project_path) = host.workspace_path.clone() else {
            self.working_tree.clear();
            self.reset_files_list(0);
            return effects;
        };
        // The tree on disk moves under us, and the expanded set may just have
        // changed, so a cached listing is only good until something asks again.
        self.working_trees.invalidate(&project_path);
        match self.working_trees.read(&project_path) {
            Query::Ready(entries) => {
                self.working_tree = (*entries).clone();
                if self.files_filter.read(cx).content().trim().is_empty() {
                    self.reset_files_list(entries.len());
                }
            }
            Query::Pending => {}
            Query::Missing(token) => {
                let expanded = self.expanded_paths.clone();
                let workspace = raku_client::WorkspaceClient::new(self.daemon.client());
                cx.spawn(async move |panel, cx| {
                    let entries = cx
                        .background_executor()
                        .spawn({
                            let path = project_path.clone();
                            async move {
                                match workspace.request(raku_client::WorkspaceOperation::ListTree {
                                    root: path,
                                    expanded_paths: expanded.into_iter().collect(),
                                }) {
                                    Ok(raku_client::WorkspaceResult::WorkingTree { entries }) => {
                                        entries
                                            .into_iter()
                                            .map(|entry| WorkingTreeEntry {
                                                file_icon: (!entry.is_dir)
                                                    .then(|| file_icon_for_name(&entry.name)),
                                                relative_path: entry.relative_path,
                                                absolute_path: entry.absolute_path,
                                                name: entry.name,
                                                is_dir: entry.is_dir,
                                                expanded: entry.expanded,
                                                depth: entry.depth,
                                            })
                                            .collect()
                                    }
                                    Ok(_) | Err(_) => Vec::new(),
                                }
                            }
                        })
                        .await;
                    panel
                        .update(cx, |panel, cx| {
                            let workspace_matches = panel
                                .host_context(cx)
                                .and_then(|host| host.workspace_path)
                                .is_some_and(|path| path == project_path);
                            if panel.working_trees.fulfill(token, entries.clone())
                                && workspace_matches
                            {
                                panel.working_tree = entries;
                                if panel.files_filter.read(cx).content().trim().is_empty() {
                                    panel.reset_files_list(panel.working_tree.len());
                                }
                                cx.notify();
                            }
                        })
                        .ok();
                })
                .detach();
            }
        }
        effects
    }
}
