use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::Context as _;

use super::*;
use crate::md::file_links::strip_file_location;
use crate::ui::ActivationExt;

const TAB_SCROLL_FADE_WIDTH: f32 = 24.0;
const REVIEW_DIFF_FILE_HEADER_HEIGHT: f32 = 36.0;
const RIGHT_PANEL_ICON_SIZE: f32 = 20.0;
const RIGHT_PANEL_FOLDER_ICON_SIZE: f32 = 16.0;
const RIGHT_PANEL_FILE_ICON_SIZE: f32 = 13.0;
const RIGHT_PANEL_TOGGLE_SIZE: f32 = 28.0;
const RIGHT_TITLEBAR_INSET: f32 = 14.0;
const RIGHT_TITLEBAR_GAP: f32 = 6.0;
const WORKING_TREE_LEADING_SIZE: f32 = 14.0;
const WORKING_TREE_FONT_SIZE: f32 = 14.0;
const MAX_ATTACHMENT_PREVIEW_BYTES: usize = 2 * 1024 * 1024;

fn file_menu_items(path: PathBuf) -> Vec<MenuItem> {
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
pub(super) struct AttachmentFile {
    path: PathBuf,
    reference: Option<String>,
    name: SharedString,
}

impl AttachmentFile {
    pub(super) fn for_preview(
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
        let is_pdf = super::artifacts::is_pdf_file(name);
        let is_text = file_highlighter_language(name) != "text"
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

    fn editor_path(&self) -> String {
        // Keep attachment snapshots separate from editable workspace files.
        format!("attachment:{}", self.path.display())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct WorkingTreeEntry {
    relative_path: String,
    absolute_path: PathBuf,
    name: String,
    is_dir: bool,
    file_icon: Option<&'static str>,
    expanded: bool,
    depth: usize,
}

fn filtered_working_tree_entries(
    root: &Path,
    files: &[FileEntry],
    filter: &str,
    collapsed_paths: &HashSet<PathBuf>,
) -> Vec<WorkingTreeEntry> {
    let filter = filter.trim().replace('\\', "/").to_lowercase();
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
enum TranscriptLinkRoute {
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
pub(super) fn markdown_workspace_file(target: &str) -> Option<PathBuf> {
    // Stop at the first path separator before scanning a potentially large data URL.
    if target.split(['/', '\\']).next()?.contains(':') {
        return None;
    }
    let decoded = percent_decode_file_path(target.split(['?', '#']).next()?);
    let mut relative = PathBuf::new();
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

fn normalized_path(path: &Path) -> PathBuf {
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

fn transcript_link_route(target: &str, workspace: Option<&Path>) -> TranscriptLinkRoute {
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

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum ReviewDiffTreeRow {
    Directory {
        path: String,
        name: String,
        depth: usize,
        expanded: bool,
    },
    File {
        file_index: usize,
        depth: usize,
    },
}

/// Select from a compact, embedded subset of Material Icon Theme rather than
/// shipping its entire icon catalog. The SVG path is resolved once per entry
/// during the directory scan, not on every row paint.
pub(super) fn file_icon_for_path(path: &str) -> &'static str {
    let name = Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(path);
    file_icon_for_name(name)
}

fn review_diff_gap_icon_path(direction: crate::review_diff::ExpansionDirection) -> &'static str {
    match direction {
        // Pierre's direction attributes and rendered chevrons are inverted by
        // CSS. Raku names the data operation directly, so encode the resulting
        // visual here: reveal-from-start points down; reveal-from-end points up.
        crate::review_diff::ExpansionDirection::Start => "icons/chevron-down.svg",
        crate::review_diff::ExpansionDirection::End => "icons/chevron-up.svg",
        crate::review_diff::ExpansionDirection::Both
        | crate::review_diff::ExpansionDirection::All => "icons/chevrons-up-down.svg",
    }
}

fn review_diff_gap_tooltip(direction: crate::review_diff::ExpansionDirection) -> String {
    match direction {
        crate::review_diff::ExpansionDirection::Start => tr!("diff.expand_context_below"),
        crate::review_diff::ExpansionDirection::End => tr!("diff.expand_context_above"),
        crate::review_diff::ExpansionDirection::Both => tr!("diff.expand_context"),
        crate::review_diff::ExpansionDirection::All => tr!("diff.expand_all_context"),
    }
}

fn review_diff_gap_directions(
    position: crate::review_diff::GapPosition,
    chunked: bool,
) -> &'static [crate::review_diff::ExpansionDirection] {
    use crate::review_diff::{ExpansionDirection, GapPosition};

    match (position, chunked) {
        (GapPosition::Leading, _) => &[ExpansionDirection::End],
        (GapPosition::Trailing, _) => &[ExpansionDirection::Start],
        (GapPosition::Between, false) => &[ExpansionDirection::Both],
        (GapPosition::Between, true) => &[ExpansionDirection::Start, ExpansionDirection::End],
    }
}

fn review_diff_directory_paths(files: &[crate::review_diff::File]) -> HashSet<String> {
    let mut paths = HashSet::new();
    for file in files {
        let parts = file.path.split('/').collect::<Vec<_>>();
        let mut path = String::new();
        for part in parts.iter().take(parts.len().saturating_sub(1)) {
            if !path.is_empty() {
                path.push('/');
            }
            path.push_str(part);
            paths.insert(path.clone());
        }
    }
    paths
}

fn review_diff_tree_rows(
    files: &[crate::review_diff::File],
    expanded_paths: &HashSet<String>,
    filter: &str,
) -> Vec<ReviewDiffTreeRow> {
    let filter = filter.trim().to_ascii_lowercase();
    let filtering = !filter.is_empty();
    let mut indexes = files
        .iter()
        .enumerate()
        .filter(|(_, file)| {
            filtering
                .then(|| file.path.to_ascii_lowercase().contains(&filter))
                .unwrap_or(true)
        })
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    indexes.sort_by_key(|index| files[*index].path.to_ascii_lowercase());

    let mut rows = Vec::new();
    let mut emitted_directories = HashSet::new();
    for file_index in indexes {
        let parts = files[file_index].path.split('/').collect::<Vec<_>>();
        let mut directory = String::new();
        let mut visible = true;
        for (depth, part) in parts.iter().take(parts.len().saturating_sub(1)).enumerate() {
            if !directory.is_empty() {
                directory.push('/');
            }
            directory.push_str(part);
            let expanded = filtering || expanded_paths.contains(&directory);
            if emitted_directories.insert(directory.clone()) && visible {
                rows.push(ReviewDiffTreeRow::Directory {
                    path: directory.clone(),
                    name: (*part).to_owned(),
                    depth,
                    expanded,
                });
            }
            if !expanded {
                visible = false;
                break;
            }
        }
        if visible {
            rows.push(ReviewDiffTreeRow::File {
                file_index,
                depth: parts.len().saturating_sub(1),
            });
        }
    }
    rows
}

/// How wide and tall a diff row is drawn. The Review panel is a reading
/// surface; the copy embedded in a transcript activity is a summary and gives
/// its space back to the code.
#[derive(Clone, Copy)]
pub(super) struct DiffRowStyle {
    gutter_width: f32,
    row_height: f32,
    text_size: f32,
    /// What to put in the gutter of a row that has no line number. Git always
    /// reports positions, so this only comes up on a diff synthesized from a
    /// provider's before/after text: there the `+`/`-` marker stands in, which
    /// keeps the gutter from going blank and the meaning off color alone.
    marker_fallback: bool,
}

impl DiffRowStyle {
    /// Review-tab rows at the user's code font size. The gutter holds a
    /// right-aligned line number: ~0.6em per mono digit, five digits, plus
    /// its padding and border.
    pub(super) fn review(text_size: f32) -> Self {
        Self {
            gutter_width: (text_size * 3.0 + 14.0).round(),
            row_height: (text_size * 1.5).round(),
            text_size,
            marker_fallback: false,
        }
    }

    /// The same rows the Review tab draws, so an edit reads the same wherever
    /// it is opened.
    pub(super) fn activity(text_size: f32) -> Self {
        Self {
            marker_fallback: true,
            ..Self::review(text_size)
        }
    }

    pub(super) fn gutter_width(&self) -> f32 {
        self.gutter_width
    }
}

/// Selection identity for one diff code row. Selection resolves a drag by
/// looking rows up by key, so every row must have its own.
///
/// Rows with line numbers key on them: they survive Review's gap expansion,
/// where a revealed gap shifts every later row's index. Rows without them — a
/// diff synthesized from a provider's before/after text — key on the row index
/// instead, which is stable there because an activity diff is only ever
/// rebuilt whole. Keying those on their (absent) numbers gave every added row
/// the same key, and a drag resolved against whichever duplicate registered
/// first: selections jumped rows, skipped wrapped lines, and collapsed when
/// the head crossed into context.
fn diff_row_selection_key(
    key_prefix: &str,
    line: &crate::review_diff::Line,
    index: usize,
) -> String {
    let kind = match &line.kind {
        crate::review_diff::LineKind::Context => "context",
        crate::review_diff::LineKind::Addition => "addition",
        crate::review_diff::LineKind::Deletion => "deletion",
        _ => "other",
    };
    match (line.old_line, line.new_line) {
        (None, None) => format!("{key_prefix}-line-{}-{kind}-i{index}", line.file_index),
        (old, new) => format!(
            "{key_prefix}-line-{}-{kind}-{}-{}",
            line.file_index,
            old.unwrap_or(0),
            new.unwrap_or(0),
        ),
    }
}

/// One context, addition, or deletion row, shared by the Review panel and the
/// diff inside an expanded file-change activity so the two never drift.
pub(super) fn render_diff_code_row(
    line: &crate::review_diff::Line,
    index: usize,
    key_prefix: &str,
    selection: &TranscriptSelection,
    style: DiffRowStyle,
    theme: &Theme,
) -> AnyElement {
    let semantic_body_opacity = if theme.is_dark { 0.20 } else { 0.12 };
    let semantic_gutter_opacity = if theme.is_dark { 0.15 } else { 0.09 };
    let (marker, body_background, gutter_background, edge, number_color) = match &line.kind {
        crate::review_diff::LineKind::Addition => (
            "+",
            Some(theme.success.opacity(semantic_body_opacity)),
            Some(theme.success.opacity(semantic_gutter_opacity)),
            Some(theme.success),
            theme.success,
        ),
        crate::review_diff::LineKind::Deletion => (
            "-",
            Some(theme.danger.opacity(semantic_body_opacity)),
            Some(theme.danger.opacity(semantic_gutter_opacity)),
            Some(theme.danger),
            theme.danger,
        ),
        _ => (" ", None, None, None, theme.text_tertiary),
    };
    let shown_line = line.new_line.or(line.old_line);
    let flat = review_diff_flat_text(line, theme);
    let selectable = md::render::selectable_flat_text(
        &flat,
        crate::md::selection::TextKey::new(diff_row_selection_key(key_prefix, line, index), 0),
        selection.clone(),
        theme.code_wash,
        theme.selection,
        false,
    );
    let gutter = div()
        .w(px(style.gutter_width))
        .min_h(px(style.row_height))
        .self_stretch()
        .flex_none()
        .pr(px(9.0))
        .flex()
        .items_start()
        .justify_end()
        .border_r_1()
        .border_color(theme.border)
        .text_color(number_color)
        .when_some(gutter_background, |gutter, background| {
            gutter.bg(background)
        })
        .child(
            shown_line
                .map(|line| line.to_string())
                .or_else(|| style.marker_fallback.then(|| marker.to_owned()))
                .unwrap_or_default(),
        );
    let body = div()
        .min_h(px(style.row_height))
        .self_stretch()
        .min_w_0()
        .flex_1()
        .pl(px(12.0))
        .flex()
        .items_start()
        .when_some(body_background, |body, background| body.bg(background))
        .child(
            div()
                .id(SharedString::from(format!(
                    "{key_prefix}-line-content-{index}"
                )))
                .min_h(px(style.row_height))
                .min_w_0()
                .flex_1()
                .pr(px(10.0))
                .flex()
                .items_start()
                .overflow_hidden()
                .whitespace_normal()
                .child(selectable),
        );
    div()
        .id(SharedString::from(format!("{key_prefix}-row-{index}")))
        .w_full()
        .min_w_0()
        .min_h(px(style.row_height))
        // A wrapped line makes the row taller than one line. Stacked in a
        // scrolling column, a shrinkable row would be squeezed back to one
        // and paint its overflow over the row beneath it.
        .flex_none()
        .flex()
        .items_stretch()
        .font_family(md::render::MONO_FAMILY)
        .text_size(px(style.text_size))
        .line_height(px(style.row_height))
        .when_some(edge, |row, edge| row.border_l_2().border_color(edge))
        .child(gutter)
        .child(body)
        .into_any_element()
}

fn review_diff_flat_text(line: &crate::review_diff::Line, theme: &Theme) -> md::render::FlatText {
    let text = line.content.clone();
    let palette = MarkdownPalette::from_theme(theme);
    let code_font = default_font(md::render::MONO_FAMILY);
    let mut runs = Vec::with_capacity(line.tokens.len() * 2 + 1);
    let mut offset = 0;
    let mut push = |len: usize, color: Hsla| {
        if len > 0 {
            runs.push(TextRun {
                len,
                font: code_font.clone(),
                color,
                background_color: None,
                underline: None,
                strikethrough: None,
            });
        }
    };
    for token in &line.tokens {
        if token.range.start > offset {
            push(token.range.start - offset, theme.text_secondary);
        }
        push(token.range.len(), palette.token(token.class));
        offset = token.range.end;
    }
    if offset < text.len() {
        push(text.len() - offset, theme.text_secondary);
    }
    md::render::FlatText {
        text: text.into(),
        runs,
        links: Vec::new(),
        code_ranges: Vec::new(),
        math: None,
        active_link: None,
    }
}

fn file_icon_for_name(name: &str) -> &'static str {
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
fn visible_working_tree_entries(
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

/// The language name for a file, as understood by [`crate::md::highlight`].
/// Names the lexer does not know simply render unhighlighted.
fn file_highlighter_language(relative_path: &str) -> &'static str {
    let path = Path::new(relative_path);
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    let normalized_file_name = file_name.to_ascii_lowercase();

    // Lockfiles often have a generic `.lock` suffix (or no useful extension),
    // so resolve their actual serialization format before extension fallback.
    let lockfile_language = match normalized_file_name.as_str() {
        "bun.lock"
        | "composer.lock"
        | "conan.lock"
        | "deno.lock"
        | "flake.lock"
        | "npm-shrinkwrap.json"
        | "package-lock.json"
        | "package.resolved"
        | "packages.lock.json"
        | "pipfile.lock" => Some("json"),
        "cargo.lock" | "pdm.lock" | "poetry.lock" | "uv.lock" => Some("toml"),
        "chart.lock" | "gemfile.lock" | "pnpm-lock.yaml" | "podfile.lock" | "pubspec.lock"
        | "yarn.lock" => Some("yaml"),
        "mix.lock" => Some("elixir"),
        _ => None,
    };
    if let Some(language) = lockfile_language {
        return language;
    }

    if file_name == "Makefile" || file_name.starts_with("Makefile.") {
        return "make";
    }
    if normalized_file_name == "dockerfile" || normalized_file_name.starts_with("dockerfile.") {
        return "dockerfile";
    }

    match path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("rs") => "rust",
        Some("ts" | "mts" | "cts") => "typescript",
        Some("tsx") => "tsx",
        Some("js" | "jsx" | "mjs" | "cjs") => "javascript",
        Some("py" | "pyi") => "python",
        Some("go") => "go",
        Some("c") => "c",
        Some("h" | "hpp" | "hh" | "hxx" | "cc" | "cpp" | "cxx") => "cpp",
        Some("m" | "mm") => "objc",
        Some("java" | "kt" | "kts") => "java",
        Some("cs") => "csharp",
        Some("scala" | "sc") => "scala",
        Some("rb" | "rake" | "gemspec") => "ruby",
        Some("swift") => "swift",
        Some("json" | "jsonc" | "json5") => "json",
        Some("yaml" | "yml") => "yaml",
        Some("toml") => "toml",
        Some("ini" | "cfg" | "conf") => "ini",
        Some("sh" | "bash" | "zsh" | "fish") => "bash",
        Some("css" | "scss" | "sass" | "less") => "css",
        Some("html" | "htm" | "xml" | "svg" | "vue" | "svelte") => "html",
        Some("sql") => "sql",
        Some("diff" | "patch") => "diff",
        Some("md" | "markdown" | "mdx") => "markdown",
        _ => "text",
    }
}

pub(super) fn is_svg_file(path: &str) -> bool {
    Path::new(path)
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("svg"))
}

pub(super) fn is_image_file(path: &str) -> bool {
    is_svg_file(path) || image::ImageFormat::from_path(path).is_ok()
}

/// GPUI's general ImageSource also admits UI callbacks, so it cannot cross
/// threads. These two in-memory variants can be safely returned by a worker.
#[derive(Clone)]
pub(super) enum FileImageSource {
    Encoded(Arc<gpui::Image>),
    Rendered(Arc<gpui::RenderImage>),
}

impl From<FileImageSource> for gpui::ImageSource {
    fn from(source: FileImageSource) -> Self {
        match source {
            FileImageSource::Encoded(image) => image.into(),
            FileImageSource::Rendered(image) => image.into(),
        }
    }
}

/// Prepare encoded image sources on a worker, including hashing their bytes.
/// GPUI's asset cache handles decoding without putting it on the frame path.
fn file_image_source(bytes: Vec<u8>, path: &str) -> anyhow::Result<FileImageSource> {
    anyhow::ensure!(
        bytes.len() <= raku_protocol::attachments::MAX_ATTACHMENT_BYTES,
        "image exceeds 32 MB"
    );
    if is_svg_file(path) {
        return Ok(FileImageSource::Encoded(Arc::new(gpui::Image::from_bytes(
            gpui::ImageFormat::Svg,
            bytes,
        ))));
    }
    let format = image::guess_format(&bytes).or_else(|_| image::ImageFormat::from_path(path))?;
    let (width, height) =
        image::ImageReader::with_format(std::io::Cursor::new(&bytes), format).into_dimensions()?;
    anyhow::ensure!(
        u64::from(width) * u64::from(height) <= 32_000_000,
        "image dimensions are too large to preview"
    );
    if let Some(format) = gpui::ImageFormat::from_mime_type(format.to_mime_type()) {
        return Ok(FileImageSource::Encoded(Arc::new(gpui::Image::from_bytes(
            format, bytes,
        ))));
    }

    // Some file formats, such as TGA, are supported by `image` but are not
    // clipboard formats in GPUI. Decode those on this worker as well.
    let mut buffer = image::load_from_memory_with_format(&bytes, format)?.into_rgba8();
    for pixel in buffer.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    Ok(FileImageSource::Rendered(Arc::new(gpui::RenderImage::new(
        [image::Frame::new(buffer)],
    ))))
}

struct LoadedRightPanelFile {
    content: String,
    writable: bool,
    local_path: Option<PathBuf>,
    image: Option<Result<FileImageSource, String>>,
    pdf_path: Option<Result<PathBuf, String>>,
    pdf_fingerprint: Option<(u64, Option<std::time::SystemTime>)>,
    csv: Option<Result<Arc<super::artifacts::CsvTable>, String>>,
}

impl LoadedRightPanelFile {
    fn text(content: String, writable: bool, local_path: Option<PathBuf>) -> Self {
        Self {
            content,
            writable,
            local_path,
            image: None,
            pdf_path: None,
            pdf_fingerprint: None,
            csv: None,
        }
    }

    fn svg(content: String, local_path: Option<PathBuf>) -> Self {
        let image = file_image_source(content.as_bytes().to_vec(), "preview.svg")
            .map_err(|error| error.to_string());
        Self {
            content,
            writable: true,
            local_path,
            image: Some(image),
            pdf_path: None,
            pdf_fingerprint: None,
            csv: None,
        }
    }

    fn csv(
        content: String,
        writable: bool,
        local_path: Option<PathBuf>,
        csv: Result<Arc<super::artifacts::CsvTable>, String>,
    ) -> Self {
        Self {
            content,
            writable,
            local_path,
            image: None,
            pdf_path: None,
            pdf_fingerprint: None,
            csv: Some(csv),
        }
    }

    fn pdf(
        pdf_path: Result<PathBuf, String>,
        pdf_fingerprint: Option<(u64, Option<std::time::SystemTime>)>,
    ) -> Self {
        Self {
            content: String::new(),
            writable: false,
            local_path: None,
            image: None,
            pdf_path: Some(pdf_path),
            pdf_fingerprint,
            csv: None,
        }
    }
}

/// Whether a workspace file is gone from disk, as opposed to unreadable. Only
/// answers for a workspace this machine can see: a remote one cannot be
/// probed locally, so its files are never reported deleted. Worker-only.
fn workspace_file_was_deleted(project_path: &Path, relative_path: &str) -> bool {
    std::fs::metadata(project_path).is_ok_and(|meta| meta.is_dir())
        && std::fs::symlink_metadata(project_path.join(relative_path))
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
}

/// Shared by the file preview and transcript. Run only on a background worker.
pub(super) fn read_workspace_image(
    workspace: &raku_client::WorkspaceClient,
    project_path: &Path,
    relative_path: &str,
) -> anyhow::Result<FileImageSource> {
    let raku_client::WorkspaceResult::FileBytes { bytes } =
        workspace.request(raku_client::WorkspaceOperation::ReadFileBytes {
            root: project_path.to_path_buf(),
            relative_path: PathBuf::from(relative_path),
        })?
    else {
        anyhow::bail!("the daemon returned an invalid image response");
    };
    file_image_source(bytes, relative_path)
}

/// Reads text, image, PDF, or CSV bytes from the daemon. Only called on a
/// worker by [`Raku::read_right_panel_file_into_editor`], never from a frame.
fn read_right_panel_file(
    workspace: &raku_client::WorkspaceClient,
    project_path: &Path,
    relative_path: &str,
) -> LoadedRightPanelFile {
    if super::artifacts::is_pdf_file(relative_path) {
        let local_candidate = project_path.join(relative_path);
        if let Ok(meta) = std::fs::metadata(&local_candidate)
            && meta.is_file()
        {
            return LoadedRightPanelFile::pdf(
                Ok(local_candidate),
                Some((meta.len(), meta.modified().ok())),
            );
        }
        let pdf = (|| -> anyhow::Result<PathBuf> {
            let raku_client::WorkspaceResult::FileBytes { bytes } =
                workspace.request(raku_client::WorkspaceOperation::ReadFileBytes {
                    root: project_path.to_path_buf(),
                    relative_path: PathBuf::from(relative_path),
                })?
            else {
                anyhow::bail!("the daemon returned an invalid PDF response");
            };
            super::artifacts::materialize_pdf_preview_cache(relative_path, &bytes)
        })();
        return LoadedRightPanelFile::pdf(pdf.map_err(|error| error.to_string()), None);
    }
    if is_image_file(relative_path) && !is_svg_file(relative_path) {
        let image = read_workspace_image(workspace, project_path, relative_path);
        return LoadedRightPanelFile {
            content: String::new(),
            writable: false,
            local_path: None,
            image: Some(image.map_err(|error| error.to_string())),
            pdf_path: None,
            pdf_fingerprint: None,
            csv: None,
        };
    }
    let local_candidate = project_path.join(relative_path);
    let local_path = std::fs::metadata(&local_candidate)
        .ok()
        .filter(|meta| meta.is_file())
        .map(|_| local_candidate);
    match workspace.request(raku_client::WorkspaceOperation::ReadTextFile {
        root: project_path.to_path_buf(),
        relative_path: PathBuf::from(relative_path),
    }) {
        Ok(raku_client::WorkspaceResult::TextFile { content }) => {
            if is_svg_file(relative_path) {
                LoadedRightPanelFile::svg(content, local_path)
            } else if super::artifacts::is_tabular_file(relative_path) {
                let table = Arc::new(super::artifacts::parse_csv(
                    &content,
                    super::artifacts::tabular_delimiter(relative_path),
                ));
                LoadedRightPanelFile::csv(content, true, local_path, Ok(table))
            } else {
                LoadedRightPanelFile::text(content, true, local_path)
            }
        }
        Ok(_) => {
            let message = tr!(
                "files.unable_to_edit",
                error = "the daemon returned an invalid file response"
            );
            if super::artifacts::is_tabular_file(relative_path) {
                LoadedRightPanelFile::csv(message.clone(), false, None, Err(message))
            } else {
                LoadedRightPanelFile::text(message, false, None)
            }
        }
        Err(error) => {
            let message = tr!("files.unable_to_edit", error = error.to_string());
            if super::artifacts::is_tabular_file(relative_path) {
                LoadedRightPanelFile::csv(message.clone(), false, None, Err(message))
            } else {
                LoadedRightPanelFile::text(message, false, None)
            }
        }
    }
}

fn read_attachment_file(
    attachment: &AttachmentFile,
    request: impl FnOnce(raku_client::Command) -> anyhow::Result<raku_client::ResponsePayload>,
) -> LoadedRightPanelFile {
    if super::artifacts::is_pdf_file(&attachment.name) {
        let pdf = (|| -> anyhow::Result<PathBuf> {
            let bytes = if let Some(reference) = attachment.reference.as_ref() {
                let command = if raku_protocol::blob::is_reference(reference) {
                    raku_client::Command::ReadBlob {
                        reference: reference.clone(),
                    }
                } else {
                    raku_client::Command::ReadAttachment {
                        reference: reference.clone(),
                        path: attachment.path.clone(),
                    }
                };
                let raku_client::ResponsePayload::BlobData { bytes } = request(command)? else {
                    anyhow::bail!("the daemon returned an invalid attachment response");
                };
                bytes
            } else {
                let root = attachment
                    .path
                    .parent()
                    .context("invalid attachment path")?;
                let name = attachment
                    .path
                    .file_name()
                    .context("invalid attachment name")?;
                let raku_client::ResponsePayload::Workspace {
                    result: raku_client::WorkspaceResult::FileBytes { bytes },
                } = request(raku_client::Command::Workspace {
                    operation: raku_client::WorkspaceOperation::ReadFileBytes {
                        root: root.to_owned(),
                        relative_path: PathBuf::from(name),
                    },
                })?
                else {
                    anyhow::bail!("the daemon returned an invalid file response");
                };
                bytes
            };
            super::artifacts::materialize_pdf_preview_cache(&attachment.editor_path(), &bytes)
        })();
        return LoadedRightPanelFile::pdf(pdf.map_err(|error| error.to_string()), None);
    }

    let read = (|| -> anyhow::Result<String> {
        if let Some(reference) = attachment.reference.as_ref() {
            let command = if raku_protocol::blob::is_reference(reference) {
                raku_client::Command::ReadBlob {
                    reference: reference.clone(),
                }
            } else {
                raku_client::Command::ReadAttachment {
                    reference: reference.clone(),
                    path: attachment.path.clone(),
                }
            };
            let raku_client::ResponsePayload::BlobData { bytes } = request(command)? else {
                anyhow::bail!("the daemon returned an invalid attachment response");
            };
            return attachment_text(bytes);
        }

        // Older persisted attachments carry only a daemon-host path. Read it
        // through the daemon too, even when it lives outside the workspace.
        let root = attachment
            .path
            .parent()
            .context("invalid attachment path")?;
        let name = attachment
            .path
            .file_name()
            .context("invalid attachment name")?;
        let raku_client::ResponsePayload::Workspace {
            result: raku_client::WorkspaceResult::TextFile { content },
        } = request(raku_client::Command::Workspace {
            operation: raku_client::WorkspaceOperation::ReadTextFile {
                root: root.to_owned(),
                relative_path: PathBuf::from(name),
            },
        })?
        else {
            anyhow::bail!("the daemon returned an invalid file response");
        };
        attachment_text(content.into_bytes())
    })();
    match read {
        Ok(content) => {
            if super::artifacts::is_tabular_file(&attachment.name) {
                let table = Arc::new(super::artifacts::parse_csv(
                    &content,
                    super::artifacts::tabular_delimiter(&attachment.name),
                ));
                LoadedRightPanelFile::csv(content, false, None, Ok(table))
            } else {
                LoadedRightPanelFile::text(content, false, None)
            }
        }
        Err(error) => {
            let message = tr!("files.unable_to_open", error = error.to_string());
            if super::artifacts::is_tabular_file(&attachment.name) {
                LoadedRightPanelFile::csv(message.clone(), false, None, Err(message))
            } else {
                LoadedRightPanelFile::text(message, false, None)
            }
        }
    }
}

fn attachment_text(bytes: Vec<u8>) -> anyhow::Result<String> {
    anyhow::ensure!(
        bytes.len() <= MAX_ATTACHMENT_PREVIEW_BYTES,
        tr!("files.preview_too_large")
    );
    anyhow::ensure!(!bytes.contains(&0), tr!("files.binary_preview_unavailable"));
    let mut text = String::from_utf8(bytes)?;
    if text.starts_with('\u{feff}') {
        text.drain(..'\u{feff}'.len_utf8());
    }
    Ok(text)
}

impl RightPanelSurface {
    // Keep the browser and terminal implementations while their entry points are hidden.
    #[allow(dead_code)]
    fn new_browser() -> Self {
        Self::Browser(Uuid::new_v4())
    }

    #[allow(dead_code)]
    pub(super) fn new_terminal() -> Self {
        Self::Terminal(Uuid::new_v4())
    }

    fn terminal_id(&self) -> Option<Uuid> {
        match self {
            Self::Terminal(id) => Some(*id),
            _ => None,
        }
    }

    fn browser_id(&self) -> Option<Uuid> {
        match self {
            Self::Browser(id) => Some(*id),
            _ => None,
        }
    }

    fn take_editor_path_on_close(self, files_selected_path: &mut Option<String>) -> Option<String> {
        match self {
            Self::Files => files_selected_path.take(),
            Self::File(path) => Some(path),
            Self::AttachmentFile(attachment) => Some(attachment.editor_path()),
            _ => None,
        }
    }

    fn label(&self) -> String {
        match self {
            Self::Browser(_) => tr!("right_panel.browser"),
            Self::Terminal(_) => tr!("right_panel.terminal"),
            Self::BackgroundWork { key, title } => {
                if title.is_empty() {
                    match key.kind {
                        BackgroundWorkKind::Process => tr!("background.process"),
                        BackgroundWorkKind::Monitor => tr!("background.monitor"),
                        BackgroundWorkKind::Subagent => tr!("background.subagent"),
                    }
                } else {
                    title.clone()
                }
            }
            Self::Files => tr!("right_panel.files"),
            Self::Diff => tr!("right_panel.diff"),
            Self::Context => tr!("context_inspector.title"),
            Self::File(path) => path.rsplit('/').next().unwrap_or(path).to_owned(),
            Self::AttachmentFile(attachment) => attachment.name.to_string(),
            Self::PastedText { name, .. } => name.to_string(),
            Self::SideChat { title, .. } => title.to_string(),
        }
    }

    fn icon_path(&self) -> &'static str {
        match self {
            Self::Browser(_) => "icons/globe.svg",
            Self::Terminal(_) => "icons/terminal.svg",
            Self::BackgroundWork { key, .. } => work_kind_icon(key.kind),
            Self::Files => "icons/folder.svg",
            Self::Diff => "icons/file-diff.svg",
            Self::Context => "icons/eye.svg",
            Self::File(path) => file_icon_for_path(path),
            Self::AttachmentFile(attachment) => file_icon_for_path(&attachment.name),
            Self::PastedText { .. } => "icons/file.svg",
            Self::SideChat { .. } => "icons/ant/messages.svg",
        }
    }
}

fn right_panel_tab_label(surface: &RightPanelSurface, files_selected_path: Option<&str>) -> String {
    let label = match surface {
        RightPanelSurface::Files => files_selected_path
            .and_then(|path| Path::new(path).file_name())
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| tr!("right_panel.files")),
        _ => surface.label(),
    };
    single_line_label(&label)
}

fn right_panel_tab_icon(
    surface: &RightPanelSurface,
    files_selected_path: Option<&str>,
) -> &'static str {
    match surface {
        RightPanelSurface::Files => files_selected_path
            .map(file_icon_for_path)
            .unwrap_or_else(|| surface.icon_path()),
        _ => surface.icon_path(),
    }
}

fn markdown_preview_menu_items(
    display_path: String,
    selected: String,
    can_side_chat: bool,
    selection: TranscriptSelection,
    raku: WeakEntity<Raku>,
) -> Vec<MenuItem> {
    let copy_text = selected.clone();
    let mut items = vec![
        MenuItem::new(tr!("menu.copy"), move |_, cx| {
            cx.write_to_clipboard(ClipboardItem::new_string(copy_text.clone()));
        })
        .icon("icons/copy.svg"),
        MenuItem::Separator,
    ];
    items.extend(file_excerpt_chat_menu_items(
        display_path,
        selected,
        can_side_chat,
        Rc::new(move || selection.clear()),
        raku,
    ));
    items
}

/// "Add to chat" and, when a side chat can start, "Start side chat" for text
/// selected in a file view. `on_use` runs first, to drop the view's selection.
fn file_excerpt_chat_menu_items(
    display_path: String,
    selected: String,
    can_side_chat: bool,
    on_use: Rc<dyn Fn()>,
    raku: WeakEntity<Raku>,
) -> Vec<MenuItem> {
    let add_raku = raku.clone();
    let add_path = display_path.clone();
    let add_text = selected.clone();
    let add_on_use = on_use.clone();
    let mut items = vec![
        MenuItem::new(tr!("common.add_to_chat"), move |window, cx| {
            let path = add_path.clone();
            let text = add_text.clone();
            add_on_use();
            let _ = add_raku.update(cx, |this, cx| {
                this.stage_file_excerpt_snippet(&path, text, cx);
                let focus = this.composer.read(cx).focus();
                window.focus(&focus, cx);
            });
        })
        .icon("icons/plus.svg"),
    ];
    if can_side_chat {
        items.push(
            MenuItem::new(tr!("side_chat.menu_item"), move |window, cx| {
                let path = display_path.clone();
                let text = selected.clone();
                on_use();
                let _ = raku.update(cx, |this, cx| {
                    this.start_side_chat_from_file_excerpt(path, text, window, cx);
                });
            })
            .icon("icons/ant/message-plus.svg"),
        );
    }
    items
}

fn csv_cell_menu_items(
    display_path: String,
    row_number: usize,
    cell_text: Option<String>,
    headers: &[String],
    row: &[String],
    can_side_chat: bool,
    raku: WeakEntity<Raku>,
) -> Vec<MenuItem> {
    let row_tsv = super::artifacts::format_csv_row_tsv(row);
    let row_markdown = super::artifacts::format_csv_row_markdown(headers, row);
    let excerpt_source = format!("{display_path} (row {row_number})");
    let add_raku = raku.clone();
    let add_source = excerpt_source.clone();
    let add_markdown = row_markdown.clone();
    let mut items = Vec::new();
    if let Some(cell_text) = cell_text {
        items.push(
            MenuItem::new(tr!("files.copy_cell"), move |_, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(cell_text.clone()));
            })
            .icon("icons/copy.svg"),
        );
    }
    items.extend([
        MenuItem::new(tr!("files.copy_row"), move |_, cx| {
            cx.write_to_clipboard(ClipboardItem::new_string(row_tsv.clone()));
        }),
        MenuItem::Separator,
        MenuItem::new(tr!("common.add_to_chat"), move |window, cx| {
            let source = add_source.clone();
            let markdown = add_markdown.clone();
            let _ = add_raku.update(cx, |this, cx| {
                this.stage_file_excerpt_snippet(&source, markdown, cx);
                let focus = this.composer.read(cx).focus();
                window.focus(&focus, cx);
            });
        })
        .icon("icons/plus.svg"),
    ]);
    if can_side_chat {
        items.push(
            MenuItem::new(tr!("side_chat.menu_item"), move |window, cx| {
                let source = excerpt_source.clone();
                let markdown = row_markdown.clone();
                let _ = raku.update(cx, |this, cx| {
                    this.start_side_chat_from_file_excerpt(source, markdown, window, cx);
                });
            })
            .icon("icons/ant/message-plus.svg"),
        );
    }
    items
}

const CSV_GUTTER_WIDTH: f32 = 48.0;
const CSV_HEADER_HEIGHT: f32 = 34.0;
const CSV_ROW_HEIGHT: f32 = 32.0;
/// Columns rendered on each side of the viewport, so a scroll step never
/// exposes an unbuilt cell before the next frame.
const CSV_COLUMN_OVERSCAN: usize = 1;

/// Left edges of each CSV column relative to the end of the row-number gutter,
/// followed by the total width of all columns (`len == columns + 1`).
fn csv_column_offsets(col_widths: &[f32]) -> Vec<f32> {
    let mut offsets = Vec::with_capacity(col_widths.len() + 1);
    let mut x = 0.0;
    offsets.push(x);
    for width in col_widths {
        x += width;
        offsets.push(x);
    }
    offsets
}

/// The columns intersecting a horizontal viewport, plus overscan. A viewport
/// that has not been laid out yet (`width <= 0`) assumes a wide panel rather
/// than building every column.
fn csv_visible_columns(
    offsets: &[f32],
    scroll_x: f32,
    viewport_width: f32,
) -> std::ops::Range<usize> {
    let cols = offsets.len().saturating_sub(1);
    let viewport_width = if viewport_width > 0.0 {
        viewport_width
    } else {
        2_000.0
    };
    let left = scroll_x - CSV_GUTTER_WIDTH;
    let right = left + viewport_width;
    let first = offsets[1..].partition_point(|&edge| edge <= left);
    let end = offsets[..cols].partition_point(|&edge| edge < right);
    let first = first.saturating_sub(CSV_COLUMN_OVERSCAN);
    let end = (end + CSV_COLUMN_OVERSCAN).min(cols);
    first.min(end)..end
}

fn file_webview_id_if_active(
    display_path: &str,
    preview: bool,
    reading: bool,
    webview_loaded_epoch: u64,
    pdf_ready: bool,
    webview_id: Option<Uuid>,
) -> Option<Uuid> {
    let active = if super::artifacts::is_pdf_file(display_path) {
        pdf_ready
    } else if super::artifacts::is_html_file(display_path) {
        preview && !(reading && webview_loaded_epoch == 0)
    } else {
        false
    };
    active.then_some(webview_id).flatten()
}

fn active_webview_id_for_state(
    right_panel_visible: bool,
    sliding: bool,
    active_surface: Option<&RightPanelSurface>,
    files_selected_path: Option<&str>,
    file_webview: impl FnOnce(&str, &str) -> Option<Uuid>,
) -> Option<Uuid> {
    if !right_panel_visible || sliding {
        return None;
    }
    match active_surface? {
        RightPanelSurface::Browser(browser_id) => Some(*browser_id),
        RightPanelSurface::Files => {
            let path = files_selected_path?;
            file_webview(path, path)
        }
        RightPanelSurface::File(path) => file_webview(path, path),
        RightPanelSurface::AttachmentFile(attachment) => {
            file_webview(&attachment.name, &attachment.editor_path())
        }
        _ => None,
    }
}

/// Where a rendered markdown preview reads its source from: a file editor's
/// live buffer, or text already held in memory such as a pasted snippet.
enum MarkdownPreviewSource<'a> {
    Editor(&'a Entity<TextInput>),
    Text(&'a str),
}

/// The markdown preview cache key for a pasted text attachment. Prefixed so
/// it can never collide with a workspace-relative file path.
fn pasted_text_preview_key(id: Uuid) -> String {
    format!("pasted-text:{id}")
}

/// Text selected in a pasted text attachment's rendered markdown, when that
/// attachment is the visible surface and is showing markdown rather than its
/// plain text.
fn selected_pasted_text_preview_text<T: AsRef<str>>(
    right_panel_visible: bool,
    active_surface: Option<&RightPanelSurface>,
    is_plain_text: impl FnOnce(Uuid) -> bool,
    selection: &crate::md::selection::Selection<T>,
) -> Option<String> {
    if !right_panel_visible {
        return None;
    }
    let RightPanelSurface::PastedText { id, .. } = active_surface? else {
        return None;
    };
    if is_plain_text(*id) {
        return None;
    }
    let expected_row = format!("file-preview-{}", pasted_text_preview_key(*id));
    selection
        .spans()
        .first()
        .is_some_and(|span| span.key.row.as_ref() == expected_row)
        .then(|| selection.selected_text())
        .flatten()
}

fn selected_markdown_preview_text<T: AsRef<str>>(
    right_panel_visible: bool,
    markdown_preview: bool,
    active_surface: Option<&RightPanelSurface>,
    files_selected_path: Option<&str>,
    selection: &crate::md::selection::Selection<T>,
    is_reading_attachment: impl FnOnce(&str) -> bool,
) -> Option<String> {
    if !right_panel_visible || !markdown_preview {
        return None;
    }
    let (display_path, editor_path) = match active_surface? {
        RightPanelSurface::Files => {
            let path = files_selected_path?;
            (path.to_owned(), path.to_owned())
        }
        RightPanelSurface::File(path) => (path.clone(), path.clone()),
        RightPanelSurface::AttachmentFile(attachment) => {
            (attachment.name.to_string(), attachment.editor_path())
        }
        _ => return None,
    };
    if file_highlighter_language(&display_path) != "markdown" || is_reading_attachment(&editor_path)
    {
        return None;
    }
    let expected_row = format!("file-preview-{editor_path}");
    let belongs_to_active_preview = selection
        .spans()
        .first()
        .is_some_and(|span| span.key.row.as_ref() == expected_row);
    belongs_to_active_preview
        .then(|| selection.selected_text())
        .flatten()
}

fn reusable_surface_index(
    surfaces: &[RightPanelSurface],
    requested: &RightPanelSurface,
) -> Option<usize> {
    match requested {
        RightPanelSurface::Browser(_) | RightPanelSurface::Terminal(_) => None,
        RightPanelSurface::BackgroundWork { key, .. } => surfaces.iter().position(|surface| {
            matches!(surface, RightPanelSurface::BackgroundWork { key: candidate, .. } if candidate == key)
        }),
        RightPanelSurface::PastedText { id, .. } => surfaces.iter().position(|surface| {
            matches!(
                surface,
                RightPanelSurface::PastedText { id: candidate, .. } if candidate == id
            )
        }),
        RightPanelSurface::SideChat { id, .. } => surfaces.iter().position(|surface| {
            matches!(surface, RightPanelSurface::SideChat { id: candidate, .. } if candidate == id)
        }),
        RightPanelSurface::Files
        | RightPanelSurface::Diff
        | RightPanelSurface::Context
        | RightPanelSurface::File(_)
        | RightPanelSurface::AttachmentFile(_) => {
            surfaces.iter().position(|surface| surface == requested)
        }
    }
}

#[derive(Clone, Copy)]
enum TabScrollFadeSide {
    Left,
    Right,
}

fn tab_scroll_fade_visibility(offset_x: Pixels, max_offset: Pixels) -> (bool, bool) {
    let scrolled = -offset_x;
    let threshold = px(0.5);
    (scrolled > threshold, max_offset - scrolled > threshold)
}

fn fade_safe_tab_offset(
    current_offset: Pixels,
    max_offset: Pixels,
    item_left: Pixels,
    item_right: Pixels,
    viewport_left: Pixels,
    viewport_right: Pixels,
) -> Pixels {
    let inset = px(TAB_SCROLL_FADE_WIDTH);
    let mut offset = current_offset;
    let visible_left = item_left + offset;
    let visible_right = item_right + offset;
    if visible_left < viewport_left + inset {
        offset += viewport_left + inset - visible_left;
    } else if visible_right > viewport_right - inset {
        offset -= visible_right - (viewport_right - inset);
    }
    offset.clamp(-max_offset, px(0.0))
}

fn tab_scroll_reveal_guard(
    scroll_handle: ScrollHandle,
    tab_index: usize,
    raku: WeakEntity<Raku>,
) -> impl IntoElement {
    canvas(
        move |_, window, _| {
            if let Some(item) = scroll_handle.bounds_for_item(tab_index) {
                let viewport = scroll_handle.bounds();
                let offset = scroll_handle.offset();
                let safe_offset = fade_safe_tab_offset(
                    offset.x,
                    scroll_handle.max_offset().x,
                    item.left(),
                    item.right(),
                    viewport.left(),
                    viewport.right(),
                );
                if safe_offset != offset.x {
                    scroll_handle.set_offset(point(safe_offset, offset.y));
                }
            }

            window.on_next_frame(move |_, cx| {
                let _ = raku.update(cx, |this, cx| {
                    if this.right_panel_pending_tab_reveal == Some(tab_index) {
                        this.right_panel_pending_tab_reveal = None;
                        cx.notify();
                    }
                });
            });
        },
        |_, _, _, _| {},
    )
    .absolute()
    .size_full()
}

fn tab_scroll_fade(
    scroll_handle: ScrollHandle,
    side: TabScrollFadeSide,
    surface: Hsla,
) -> impl IntoElement {
    canvas(
        move |bounds, _, _| {
            let (show_left, show_right) =
                tab_scroll_fade_visibility(scroll_handle.offset().x, scroll_handle.max_offset().x);
            let visible = match side {
                TabScrollFadeSide::Left => show_left,
                TabScrollFadeSide::Right => show_right,
            };
            visible.then(|| {
                let transparent = surface.opacity(0.0);
                let background = match side {
                    TabScrollFadeSide::Left => linear_gradient(
                        90.0,
                        linear_color_stop(surface, 0.0),
                        linear_color_stop(transparent, 1.0),
                    ),
                    TabScrollFadeSide::Right => linear_gradient(
                        90.0,
                        linear_color_stop(transparent, 0.0),
                        linear_color_stop(surface, 1.0),
                    ),
                };
                fill(bounds, background)
            })
        },
        |_, fade, window, _| {
            if let Some(fade) = fade {
                window.paint_quad(fade);
            }
        },
    )
    .absolute()
    .top_0()
    .bottom_0()
    .when(matches!(side, TabScrollFadeSide::Left), |element| {
        element.left_0()
    })
    .when(matches!(side, TabScrollFadeSide::Right), |element| {
        element.right_0()
    })
    .w(px(TAB_SCROLL_FADE_WIDTH))
}

#[allow(clippy::items_after_test_module)]
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_images_are_recognized_without_treating_source_files_as_images() {
        for path in [
            "assets/photo.PNG",
            "photo.jpeg",
            "animation.gif",
            "art.webp",
            "icon.SVG",
            "photo.avif",
            "photo.tif",
            "image.bmp",
        ] {
            assert!(is_image_file(path), "{path}");
        }
        for path in [
            "main.rs",
            "notes.md",
            "document.pdf",
            "svg",
            "image.png.txt",
        ] {
            assert!(!is_image_file(path), "{path}");
        }
    }

    #[test]
    fn image_previews_decode_binary_pixels_without_using_a_text_buffer() {
        let mut bytes = std::io::Cursor::new(Vec::new());
        image::RgbaImage::from_pixel(3, 2, image::Rgba([255, 0, 0, 255]))
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        let FileImageSource::Encoded(source) =
            file_image_source(bytes.into_inner(), "image.png").unwrap()
        else {
            panic!("PNG should use GPUI's encoded image cache");
        };
        let rendered = source
            .to_image_data(gpui::SvgRenderer::new(Arc::new(())))
            .unwrap();
        assert_eq!(rendered.size(0).width.0, 3);
        assert_eq!(rendered.size(0).height.0, 2);
        assert_eq!(&rendered.as_bytes(0).unwrap()[..4], &[0, 0, 255, 255]);
        assert!(file_image_source(b"not an image".to_vec(), "image.png").is_err());
        for (path, format) in [
            ("image.tga", image::ImageFormat::Tga),
            ("image.qoi", image::ImageFormat::Qoi),
        ] {
            let mut bytes = std::io::Cursor::new(Vec::new());
            image::RgbaImage::from_pixel(3, 2, image::Rgba([255, 0, 0, 255]))
                .write_to(&mut bytes, format)
                .unwrap();
            let FileImageSource::Rendered(image) =
                file_image_source(bytes.into_inner(), path).unwrap()
            else {
                panic!("{path} should be decoded on the worker");
            };
            assert_eq!(&image.as_bytes(0).unwrap()[..4], &[0, 0, 255, 255]);
        }
    }

    #[test]
    fn svg_previews_keep_editable_source_and_reflect_changed_source() {
        let source = "<?xml version=\"1.0\"?><svg xmlns=\"http://www.w3.org/2000/svg\" width=\"16\" height=\"8\"><!-- 中文 --><rect width=\"16\" height=\"8\" fill=\"red\"/></svg>";
        let renderer = gpui::SvgRenderer::new(Arc::new(()));
        for (content, pixel) in [
            (source.to_owned(), [0, 0, 255, 255]),
            (source.replace("red", "blue"), [255, 0, 0, 255]),
        ] {
            let loaded = LoadedRightPanelFile::svg(content.clone(), None);
            assert_eq!(loaded.content, content);
            assert!(loaded.writable);
            let FileImageSource::Encoded(image) = loaded.image.unwrap().unwrap() else {
                panic!("SVG should use GPUI's encoded image cache");
            };
            assert_eq!(image.bytes(), content.as_bytes());
            let rendered = image.to_image_data(renderer.clone()).unwrap();
            assert_eq!(&rendered.as_bytes(0).unwrap()[..4], &pixel);
        }
        let invalid = LoadedRightPanelFile::svg("<svg incomplete".into(), None);
        assert!(invalid.writable);
        assert_eq!(invalid.content, "<svg incomplete");
    }

    #[test]
    fn text_attachments_offer_a_preview_without_changing_image_or_directory_actions() {
        for name in [
            "report.md",
            "NOTES.MARKDOWN",
            "notes.TXT",
            "build.log",
            "app.rs",
            "LICENSE",
            "report.pdf",
        ] {
            assert!(
                AttachmentFile::for_preview(Path::new(name), None, name, false, false).is_some()
            );
        }
        for (name, is_dir, is_image) in [
            ("report.md", true, false),
            ("photo.png", false, true),
            ("archive.zip", false, false),
        ] {
            assert!(
                AttachmentFile::for_preview(Path::new(name), None, name, is_dir, is_image)
                    .is_none()
            );
        }
    }

    #[test]
    fn attachment_preview_reads_the_stored_snapshot_and_keeps_it_read_only() {
        let reference = format!("waku-attachment:{}", Uuid::new_v4());
        let attachment = AttachmentFile::for_preview(
            Path::new("/daemon/attachments/report.md"),
            Some(&reference),
            "report.md",
            false,
            false,
        )
        .unwrap();
        let loaded = read_attachment_file(&attachment, |command| {
            let raku_client::Command::ReadAttachment {
                reference: actual,
                path,
            } = command
            else {
                panic!("attachment previews must read their stored reference");
            };
            assert_eq!(actual, reference);
            assert_eq!(path, attachment.path);
            Ok(raku_client::ResponsePayload::BlobData {
                bytes: "\u{feff}# Report\n修复 #14\n".as_bytes().to_vec(),
            })
        });
        assert_eq!(loaded.content, "# Report\n修复 #14\n");
        assert!(!loaded.writable);
    }

    #[test]
    fn legacy_attachment_preview_reads_an_outside_workspace_path_through_the_daemon() {
        let attachment = AttachmentFile::for_preview(
            Path::new("/outside/project/notes.txt"),
            None,
            "notes.txt",
            false,
            false,
        )
        .unwrap();
        let loaded = read_attachment_file(&attachment, |command| {
            let raku_client::Command::Workspace {
                operation:
                    raku_client::WorkspaceOperation::ReadTextFile {
                        root,
                        relative_path,
                    },
            } = command
            else {
                panic!("legacy paths must be read by the daemon");
            };
            assert_eq!(root, Path::new("/outside/project"));
            assert_eq!(relative_path, Path::new("notes.txt"));
            Ok(raku_client::ResponsePayload::Workspace {
                result: raku_client::WorkspaceResult::TextFile {
                    content: "literal *text*\n".into(),
                },
            })
        });
        assert_eq!(loaded.content, "literal *text*\n");
        assert!(!loaded.writable);
    }

    #[test]
    fn attachment_preview_reports_missing_invalid_and_oversized_content() {
        let attachment = AttachmentFile::for_preview(
            Path::new("/daemon/missing.md"),
            Some("waku-attachment:missing"),
            "missing.md",
            false,
            false,
        )
        .unwrap();
        let loaded = read_attachment_file(&attachment, |_| anyhow::bail!("missing attachment"));
        assert!(loaded.content.contains("missing attachment"));
        assert!(!loaded.writable);
        assert!(attachment_text(Vec::new()).unwrap().is_empty());
        assert!(attachment_text(vec![0xff, 0xfe]).is_err());
        assert!(attachment_text(b"binary\0data".to_vec()).is_err());
        assert!(attachment_text(vec![b'a'; MAX_ATTACHMENT_PREVIEW_BYTES + 1]).is_err());
    }

    #[test]
    fn attachment_tabs_reuse_the_file_and_distinguish_matching_basenames() {
        let attachment = AttachmentFile::for_preview(
            Path::new("/daemon/one/report.md"),
            None,
            "report.md",
            false,
            false,
        )
        .unwrap();
        let surface = RightPanelSurface::AttachmentFile(attachment.clone());
        let surfaces = vec![surface.clone()];
        assert_eq!(reusable_surface_index(&surfaces, &surface), Some(0));
        let other = AttachmentFile {
            path: "/daemon/two/report.md".into(),
            ..attachment.clone()
        };
        assert_eq!(
            reusable_surface_index(&surfaces, &RightPanelSurface::AttachmentFile(other)),
            None
        );
        assert_eq!(right_panel_tab_label(&surface, None), "report.md");
        assert_eq!(
            right_panel_tab_icon(&surface, None),
            file_icon_for_path("report.md")
        );
        assert_ne!(attachment.editor_path(), "report.md");
    }

    #[test]
    fn relative_markdown_files_use_the_workspace_without_an_index() {
        let workspace = Path::new(env!("CARGO_MANIFEST_DIR"));
        for (target, expected) in [
            ("./Zhaomu.html", "Zhaomu.html"),
            ("Zhaomu.html#morning", "Zhaomu.html"),
            ("./docs/../My%20File.rs:12:4", "My File.rs"),
        ] {
            assert_eq!(
                transcript_link_route(target, Some(workspace)),
                TranscriptLinkRoute::ProjectFile(expected.into())
            );
        }
        for target in [
            "#section",
            "mailto:foo@example.com",
            "raku://session/foo",
            "../outside.md",
        ] {
            assert_eq!(
                transcript_link_route(target, Some(workspace)),
                TranscriptLinkRoute::External
            );
        }
        assert_eq!(
            transcript_link_route("./Zhaomu.html", None),
            TranscriptLinkRoute::External
        );
    }

    #[test]
    fn transcript_file_links_route_by_the_active_workspace() {
        let workspace = Path::new(env!("CARGO_MANIFEST_DIR"));
        let project_file = workspace.join("src/app/right_panel.rs");
        let project_file_with_line = format!("{}:1596", project_file.display());
        let project_file_with_column = format!("{}:1596:8", project_file.display());
        let relative_project_file = Path::new("src")
            .join("app")
            .join("right_panel.rs")
            .to_string_lossy()
            .into_owned();

        assert_eq!(
            transcript_link_route(&project_file_with_line, Some(workspace)),
            TranscriptLinkRoute::ProjectFile(relative_project_file.clone())
        );
        assert_eq!(
            transcript_link_route(&project_file_with_column, Some(workspace)),
            TranscriptLinkRoute::ProjectFile(relative_project_file)
        );

        let encoded_file_url =
            url::Url::from_file_path(workspace.join("My File.rs")).expect("absolute file path");
        assert_eq!(
            transcript_link_route(&format!("{encoded_file_url}#L12C4"), Some(workspace)),
            TranscriptLinkRoute::ProjectFile("My File.rs".into())
        );

        let outside_file = workspace.join("../kero/src/app.rs");
        let outside_file_with_line = format!("{}:20", outside_file.display());
        assert_eq!(
            transcript_link_route(&outside_file_with_line, Some(workspace)),
            TranscriptLinkRoute::Finder(normalized_path(&outside_file))
        );
        assert_eq!(
            transcript_link_route("https://example.com/file.rs:12", Some(workspace)),
            TranscriptLinkRoute::External
        );
    }

    #[test]
    fn inline_file_references_open_the_resolved_workspace_file() {
        let workspace = Path::new(env!("CARGO_MANIFEST_DIR"));
        let files = md::file_links::FileLinks::new(
            workspace,
            ["src/pages/articles/new.astro", "docs/配额%20#notes.md"],
        );
        for (reference, path) in [
            ("articles/new.astro:12:4", "src/pages/articles/new.astro"),
            ("配额%20#notes.md", "docs/配额%20#notes.md"),
        ] {
            let target = files.resolve(reference).expect("indexed file");
            assert_eq!(
                transcript_link_route(&target, Some(workspace)),
                TranscriptLinkRoute::ProjectFile(path.into()),
            );
        }
        let prompt = "review 下 @articles/new.astro 这个方案";
        let mentions = files.mentions(prompt);
        assert_eq!(mentions.len(), 1);
        assert_eq!(&prompt[mentions[0].0.clone()], "@articles/new.astro");
        assert_eq!(
            transcript_link_route(&mentions[0].1, Some(workspace)),
            TranscriptLinkRoute::ProjectFile("src/pages/articles/new.astro".into()),
        );
    }

    /// Selection resolves rows by key, so a repeated key makes a drag jump
    /// between the duplicates. Numbered rows keep their number-derived keys
    /// (stable across Review's gap expansion); rows a provider never
    /// positioned fall back to the row index.
    #[test]
    fn diff_row_selection_keys_are_unique_even_without_line_numbers() {
        let positionless =
            crate::review_diff::from_file_changes(&[crate::model::ActivityFileChange {
                path: "a.md".into(),
                additions: Some(2),
                deletions: Some(0),
                status: None,
                diff: Some("@@\n+one\n+two\n \n+three\n".into()),
            }]);
        let keys = positionless
            .lines
            .iter()
            .enumerate()
            .filter(|(_, line)| {
                matches!(
                    line.kind,
                    crate::review_diff::LineKind::Context
                        | crate::review_diff::LineKind::Addition
                        | crate::review_diff::LineKind::Deletion
                )
            })
            .map(|(index, line)| diff_row_selection_key("activity", line, index))
            .collect::<Vec<_>>();
        let unique = keys.iter().collect::<HashSet<_>>();
        assert_eq!(unique.len(), keys.len(), "{keys:?}");

        let numbered = crate::review_diff::Line {
            file_index: 0,
            old_line: Some(4),
            new_line: Some(6),
            kind: crate::review_diff::LineKind::Context,
            content: "kept".into(),
            tokens: Vec::new(),
        };
        assert_eq!(
            diff_row_selection_key("review-diff", &numbered, 9),
            "review-diff-line-0-context-4-6",
        );
    }

    fn review_file(path: &str) -> crate::review_diff::File {
        crate::review_diff::File {
            path: path.into(),
            additions: 1,
            deletions: 0,
            status: crate::review_diff::FileStatus::Modified,
            diff_line: None,
        }
    }

    fn review_files() -> Vec<crate::review_diff::File> {
        [
            "README.md",
            "src/app/runtime.rs",
            "src/app/view.rs",
            "src/lib.rs",
            "tests/review.rs",
        ]
        .into_iter()
        .map(review_file)
        .collect()
    }

    #[test]
    fn review_gap_expansion_icons_match_pierre_visual_directions() {
        use crate::review_diff::{ExpansionDirection, GapPosition};

        assert_eq!(
            review_diff_gap_directions(GapPosition::Leading, true),
            &[ExpansionDirection::End]
        );
        assert_eq!(
            review_diff_gap_directions(GapPosition::Trailing, true),
            &[ExpansionDirection::Start]
        );
        assert_eq!(
            review_diff_gap_directions(GapPosition::Between, false),
            &[ExpansionDirection::Both]
        );
        assert_eq!(
            review_diff_gap_directions(GapPosition::Between, true),
            &[ExpansionDirection::Start, ExpansionDirection::End]
        );

        assert_eq!(
            review_diff_gap_icon_path(ExpansionDirection::Start),
            "icons/chevron-down.svg"
        );
        assert_eq!(
            review_diff_gap_icon_path(ExpansionDirection::End),
            "icons/chevron-up.svg"
        );
        assert_eq!(
            review_diff_gap_icon_path(ExpansionDirection::Both),
            "icons/chevrons-up-down.svg"
        );
    }

    #[test]
    fn review_tree_builds_shared_directories_once() {
        let files = review_files();
        let expanded = review_diff_directory_paths(&files);
        assert_eq!(
            review_diff_tree_rows(&files, &expanded, ""),
            vec![
                ReviewDiffTreeRow::File {
                    file_index: 0,
                    depth: 0,
                },
                ReviewDiffTreeRow::Directory {
                    path: "src".into(),
                    name: "src".into(),
                    depth: 0,
                    expanded: true,
                },
                ReviewDiffTreeRow::Directory {
                    path: "src/app".into(),
                    name: "app".into(),
                    depth: 1,
                    expanded: true,
                },
                ReviewDiffTreeRow::File {
                    file_index: 1,
                    depth: 2,
                },
                ReviewDiffTreeRow::File {
                    file_index: 2,
                    depth: 2,
                },
                ReviewDiffTreeRow::File {
                    file_index: 3,
                    depth: 1,
                },
                ReviewDiffTreeRow::Directory {
                    path: "tests".into(),
                    name: "tests".into(),
                    depth: 0,
                    expanded: true,
                },
                ReviewDiffTreeRow::File {
                    file_index: 4,
                    depth: 1,
                },
            ]
        );
    }

    #[test]
    fn review_tree_collapse_hides_only_descendants() {
        let files = review_files();
        let expanded = HashSet::from(["src".to_owned()]);
        let rows = review_diff_tree_rows(&files, &expanded, "");

        assert!(rows.contains(&ReviewDiffTreeRow::Directory {
            path: "src/app".into(),
            name: "app".into(),
            depth: 1,
            expanded: false,
        }));
        assert!(rows.contains(&ReviewDiffTreeRow::File {
            file_index: 3,
            depth: 1,
        }));
        assert!(!rows.iter().any(|row| {
            matches!(
                row,
                ReviewDiffTreeRow::File { file_index, .. } if *file_index == 1 || *file_index == 2
            )
        }));
    }

    #[test]
    fn review_tree_filter_reveals_matching_path_and_ancestors() {
        let rows = review_diff_tree_rows(&review_files(), &HashSet::new(), "RUNTIME");
        assert_eq!(
            rows,
            vec![
                ReviewDiffTreeRow::Directory {
                    path: "src".into(),
                    name: "src".into(),
                    depth: 0,
                    expanded: true,
                },
                ReviewDiffTreeRow::Directory {
                    path: "src/app".into(),
                    name: "app".into(),
                    depth: 1,
                    expanded: true,
                },
                ReviewDiffTreeRow::File {
                    file_index: 1,
                    depth: 2,
                },
            ]
        );
    }

    #[test]
    fn review_render_path_only_reads_the_in_memory_snapshot() {
        let source = include_str!("right_panel.rs");
        let start = source
            .find("\n    fn render_right_panel_diff(")
            .expect("review render fn");
        let body = &source[start + 1..];
        let end = body
            .find("\n    fn render_right_panel_empty_message(")
            .expect("review render end");
        let body = &body[..end];

        for forbidden in [
            "Command::new",
            "std::fs::",
            "review_diff::collect",
            "capture_worktree_commit",
        ] {
            assert!(
                !body.contains(forbidden),
                "Review rendering must not call `{forbidden}`; prepare it in refresh_right_panel_diff"
            );
        }
    }

    /// A wrapped diff line must grow its row rather than be clipped by it.
    /// Both the panel's own rows and the shared code row have to hold this,
    /// and the shared one is also what the transcript's diff paints with.
    #[test]
    fn diff_text_rows_soft_wrap() {
        let source = include_str!("right_panel.rs");
        let panel = source
            .split_once("\n    fn render_right_panel_diff_line(")
            .expect("review diff line renderer")
            .1
            .split_once("\n    #[allow(clippy::too_many_arguments)]")
            .expect("review diff line renderer end")
            .0;
        let shared = source
            .split_once("\npub(super) fn render_diff_code_row(")
            .expect("shared diff code row")
            .1
            .split_once("\nfn review_diff_flat_text(")
            .expect("shared diff code row end")
            .0;

        for body in [panel, shared] {
            assert!(!body.contains(".whitespace_nowrap()"));
        }
        assert!(panel.matches(".whitespace_normal()").count() >= 2);
        assert!(shared.contains(".whitespace_normal()"));
        assert!(shared.contains(".min_h(px(style.row_height))"));
        assert!(!shared.contains(".h(px(style.row_height))"));
    }

    /// The render path must never reach the filesystem. This reads the source
    /// rather than the behaviour, because the cost of a regression here is a
    /// syscall per directory entry on every frame — invisible until a project
    /// is large or its volume is slow.
    #[test]
    fn the_working_tree_render_path_does_no_filesystem_work() {
        let source = include_str!("right_panel.rs");
        // Anchored on the definition's indentation so this test does not match
        // its own string literals.
        let start = source
            .find("\n    fn render_right_panel_working_tree(")
            .expect("render fn");
        let body = &source[start + 1..];
        let end = body.find("\n    fn ").unwrap_or(body.len());
        let body = &body[..end];

        for forbidden in [
            "visible_working_tree_entries",
            "read_dir",
            "std::fs::",
            "metadata(",
        ] {
            assert!(
                !body.contains(forbidden),
                "render_right_panel_working_tree must not call `{forbidden}`; \
                 walk the tree in refresh_right_panel_working_tree instead"
            );
        }
    }

    /// Same guard for the file editor, which `render_right_panel_file` reaches
    /// on every frame that draws a file tab. Opening a large file used to read
    /// it inline, so the frame that revealed the tab paid for the whole file.
    #[test]
    fn the_file_editor_render_path_does_no_filesystem_work() {
        let source = include_str!("right_panel.rs");
        let start = source
            .find("\n    fn ensure_right_panel_file_editor(")
            .expect("ensure fn");
        let body = &source[start + 1..];
        let end = body
            .find("\n    /// Reads a file into its editor")
            .unwrap_or(body.len());
        let body = &body[..end];

        for forbidden in ["read_right_panel_file(", "std::fs::", "metadata("] {
            assert!(
                !body.contains(forbidden),
                "ensure_right_panel_file_editor must not call `{forbidden}`; \
                 read the file in read_right_panel_file_into_editor instead"
            );
        }
    }

    #[test]
    fn working_tree_only_descends_into_expanded_directories() {
        let root = std::env::temp_dir().join(format!("raku-working-tree-{}", Uuid::new_v4()));
        std::fs::create_dir_all(root.join("src/nested")).unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(root.join("README.md"), "# Raku\n").unwrap();

        let collapsed = visible_working_tree_entries(&root, &HashSet::new());
        assert_eq!(
            collapsed
                .iter()
                .map(|entry| entry.relative_path.clone())
                .collect::<Vec<_>>(),
            vec!["src".to_owned(), "README.md".to_owned()]
        );

        let expanded = HashSet::from([root.join("src")]);
        let visible = visible_working_tree_entries(&root, &expanded);
        let nested = Path::new("src")
            .join("nested")
            .to_string_lossy()
            .into_owned();
        let main_rs = Path::new("src")
            .join("main.rs")
            .to_string_lossy()
            .into_owned();
        assert_eq!(
            visible
                .iter()
                .map(|entry| (entry.relative_path.clone(), entry.depth))
                .collect::<Vec<_>>(),
            vec![
                ("src".to_owned(), 0),
                (nested, 1),
                (main_rs, 1),
                ("README.md".to_owned(), 0)
            ]
        );

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn file_filter_finds_nested_matches_and_preserves_their_parent_folders() {
        let root = Path::new("/workspace");
        let files = [
            "notes/Intro.md",
            "src/tools/README.md",
            "README.md",
            "src/lib.rs",
        ]
        .map(|path| FileEntry {
            path: path.into(),
            is_dir: false,
        });
        let rows = filtered_working_tree_entries(root, &files, " readME ", &HashSet::new());
        assert_eq!(
            rows.iter()
                .map(|entry| (entry.relative_path.as_str(), entry.depth, entry.expanded))
                .collect::<Vec<_>>(),
            [
                ("src", 0, true),
                ("src/tools", 1, true),
                ("src/tools/README.md", 2, false),
                ("README.md", 0, false)
            ]
        );
        assert_eq!(rows[2].absolute_path, root.join("src/tools/README.md"));
    }

    #[test]
    fn file_filter_matches_paths_and_allows_result_folders_to_collapse() {
        let root = Path::new("/workspace");
        let files = ["src/tools/README.md", "README.md", "src/lib.rs"].map(|path| FileEntry {
            path: path.into(),
            is_dir: false,
        });
        let collapsed = HashSet::from([root.join("src/tools")]);
        let rows = filtered_working_tree_entries(root, &files, " SRC\\ ", &collapsed);
        assert_eq!(
            rows.iter()
                .map(|entry| (entry.relative_path.as_str(), entry.expanded))
                .collect::<Vec<_>>(),
            [("src", true), ("src/tools", false), ("src/lib.rs", false)]
        );
        assert!(filtered_working_tree_entries(root, &files, "missing", &HashSet::new()).is_empty());
    }

    #[test]
    fn file_highlighter_language_follows_file_name_and_extension() {
        assert_eq!(file_highlighter_language("src/app.rs"), "rust");
        assert_eq!(file_highlighter_language("ui/panel.tsx"), "tsx");
        assert_eq!(file_highlighter_language("Sources/App.swift"), "swift");
        assert_eq!(file_highlighter_language("Makefile"), "make");
        assert_eq!(file_highlighter_language("src/native.hpp"), "cpp");
        assert_eq!(file_highlighter_language("LICENSE"), "text");

        for (path, expected_language) in [
            ("bun.lock", "json"),
            ("package-lock.json", "json"),
            ("deno.lock", "json"),
            ("composer.lock", "json"),
            ("Pipfile.lock", "json"),
            ("Package.resolved", "json"),
            ("Cargo.lock", "toml"),
            ("uv.lock", "toml"),
            ("poetry.lock", "toml"),
            ("pnpm-lock.yaml", "yaml"),
            ("yarn.lock", "yaml"),
            ("Podfile.lock", "yaml"),
            ("Gemfile.lock", "yaml"),
            ("mix.lock", "elixir"),
        ] {
            assert_eq!(file_highlighter_language(path), expected_language, "{path}");
        }
    }

    /// The editor colours code with the in-house lexer, so what matters is that
    /// the names `file_highlighter_language` produces are ones the lexer knows.
    /// The few it does not are listed here deliberately: they render as plain
    /// monospace rather than silently looking broken.
    #[test]
    fn mapped_languages_resolve_in_the_in_house_lexer() {
        use crate::md::highlight::{Lang, lang_for_tag};

        for (language, expected) in [
            ("rust", Some(Lang::Rust)),
            ("tsx", Some(Lang::Script)),
            ("swift", Some(Lang::Swift)),
            ("json", Some(Lang::Json)),
            ("toml", Some(Lang::Toml)),
            ("yaml", Some(Lang::Yaml)),
            ("make", Some(Lang::Shell)),
            ("cpp", Some(Lang::C)),
            ("markdown", Some(Lang::Markdown)),
            // Not yet lexed; these fall back to unhighlighted monospace.
            ("elixir", None),
            ("text", None),
        ] {
            assert_eq!(lang_for_tag(language), expected, "{language}");
        }
    }

    #[test]
    fn the_editor_lexer_colours_code_it_recognises() {
        use crate::md::highlight::{Carry, Lang, TokenClass, tokenize_line};

        let line = r#"export function Card({ title }: { title: string }) {"#;
        let spans = tokenize_line(Lang::Script, line, Carry::None)
            .0
            .into_iter()
            .map(|token| (&line[token.range], token.class))
            .collect::<Vec<_>>();

        assert!(spans.contains(&("export", TokenClass::Keyword)));
        assert!(spans.contains(&("function", TokenClass::Keyword)));
        assert!(spans.contains(&("Card", TokenClass::Function)));
    }

    #[test]
    fn working_tree_file_icons_follow_names_and_extensions() {
        assert_eq!(file_icon_for_name("main.rs"), "icons/file-types/rust.svg");
        assert_eq!(
            file_icon_for_name("Panel.tsx"),
            "icons/file-types/react.svg"
        );
        assert_eq!(
            file_icon_for_name("README.md"),
            "icons/file-types/readme.svg"
        );
        assert_eq!(
            file_icon_for_name("Dockerfile.dev"),
            "icons/file-types/docker.svg"
        );
        assert_eq!(file_icon_for_name("bun.lock"), "icons/file-types/bun.svg");
        assert_eq!(
            file_icon_for_name("pnpm-lock.yaml"),
            "icons/file-types/pnpm.svg"
        );
        assert_eq!(
            file_icon_for_name("vite.config.ts"),
            "icons/file-types/vite.svg"
        );
        assert_eq!(
            file_icon_for_name("unknown.data"),
            "icons/file-types/file.svg"
        );
    }

    #[test]
    fn files_tab_uses_the_selected_file_name_and_icon() {
        let files = RightPanelSurface::Files;
        assert_eq!(right_panel_tab_label(&files, None), "Files");
        assert_eq!(
            right_panel_tab_label(&files, Some("packages/desktop/bun.lock")),
            "bun.lock"
        );
        assert_eq!(
            right_panel_tab_icon(&files, Some("packages/desktop/bun.lock")),
            "icons/file-types/bun.svg"
        );

        let file = RightPanelSurface::File("src/main.rs".into());
        assert_eq!(right_panel_tab_label(&file, None), "main.rs");
        assert_eq!(
            right_panel_tab_icon(&file, None),
            "icons/file-types/rust.svg"
        );
    }

    #[test]
    fn closing_files_returns_the_next_files_tab_to_root() {
        let mut selection = Some("src/main.rs".to_owned());
        let other = RightPanelSurface::File("README.md".into());
        assert_eq!(
            other.take_editor_path_on_close(&mut selection).as_deref(),
            Some("README.md")
        );
        assert_eq!(selection.as_deref(), Some("src/main.rs"));

        let closed = RightPanelSurface::Files.take_editor_path_on_close(&mut selection);
        assert_eq!(closed.as_deref(), Some("src/main.rs"));
        assert!(selection.is_none());
        assert_eq!(
            right_panel_tab_label(&RightPanelSurface::Files, selection.as_deref()),
            "Files"
        );
    }

    #[test]
    fn right_panel_tab_titles_stay_on_one_line() {
        let source = include_str!("right_panel.rs");
        let header = source
            .split_once("\n    fn render_right_panel_header(")
            .expect("right panel header renderer")
            .1
            .split_once("\n    fn render_right_panel_files(")
            .expect("right panel header renderer end")
            .0;

        assert!(header.contains(".truncate()"));
        assert!(!header.contains(".line_clamp(1)"));

        let background = RightPanelSurface::BackgroundWork {
            key: BackgroundWorkKey::new(BackgroundWorkKind::Process, "process-1"),
            title: "node -e '\n  const value = 1'".into(),
        };
        assert_eq!(
            right_panel_tab_label(&background, None),
            "node -e ' const value = 1'"
        );
    }

    #[test]
    fn only_reuses_single_instance_surface_tabs() {
        let browser = RightPanelSurface::new_browser();
        let terminal = RightPanelSurface::new_terminal();
        let background = RightPanelSurface::BackgroundWork {
            key: BackgroundWorkKey::new(BackgroundWorkKind::Process, "process-1"),
            title: "Process one".into(),
        };
        let surfaces = vec![
            browser,
            terminal,
            background,
            RightPanelSurface::Files,
            RightPanelSurface::Diff,
        ];

        assert_eq!(
            reusable_surface_index(&surfaces, &RightPanelSurface::new_browser()),
            None
        );
        assert_eq!(
            reusable_surface_index(&surfaces, &RightPanelSurface::new_terminal()),
            None
        );
        assert_eq!(
            reusable_surface_index(
                &surfaces,
                &RightPanelSurface::BackgroundWork {
                    key: BackgroundWorkKey::new(BackgroundWorkKind::Process, "process-1"),
                    title: "Renamed process".into(),
                },
            ),
            Some(2)
        );
        assert_eq!(
            reusable_surface_index(&surfaces, &RightPanelSurface::Files),
            Some(3)
        );
        assert_eq!(
            reusable_surface_index(&surfaces, &RightPanelSurface::Diff),
            Some(4)
        );
    }

    #[test]
    fn pasted_text_tabs_reuse_the_attachment_they_were_opened_from() {
        let id = Uuid::new_v4();
        let surfaces = vec![RightPanelSurface::PastedText {
            id,
            name: "Pasted text".into(),
            text: "first paste".into(),
        }];
        assert_eq!(
            reusable_surface_index(
                &surfaces,
                &RightPanelSurface::PastedText {
                    id,
                    name: "Pasted text".into(),
                    text: "first paste".into(),
                },
            ),
            Some(0)
        );
        assert_eq!(
            reusable_surface_index(
                &surfaces,
                &RightPanelSurface::PastedText {
                    id: Uuid::new_v4(),
                    name: "Pasted text".into(),
                    text: "second paste".into(),
                },
            ),
            None
        );
        assert_eq!(right_panel_tab_label(&surfaces[0], None), "Pasted text");
        assert_eq!(right_panel_tab_icon(&surfaces[0], None), "icons/file.svg");
    }

    #[test]
    fn right_panel_state_isolated_by_session() {
        let session_with_terminal = Uuid::new_v4();
        let other_session = Uuid::new_v4();
        let terminal_id = Uuid::new_v4();
        let mut states = HashMap::new();
        let mut terminal_state = RightPanelSessionState::empty(true);
        terminal_state.surfaces = vec![RightPanelSurface::Terminal(terminal_id)];
        terminal_state.active_surface = Some(0);
        terminal_state.file_tree_visible = false;
        terminal_state.file_tree_width = 248.0;
        states.insert(session_with_terminal, terminal_state);

        let other_state = RightPanelSessionState::take_or_closed(&mut states, other_session);
        assert!(!other_state.visible);
        assert!(other_state.surfaces.is_empty());
        assert_eq!(other_state.active_surface, None);
        assert!(other_state.file_tree_visible);
        assert_eq!(other_state.file_tree_width, DEFAULT_FILE_TREE_WIDTH);

        let restored = RightPanelSessionState::take_or_closed(&mut states, session_with_terminal);
        assert!(restored.visible);
        assert_eq!(
            restored.surfaces,
            vec![RightPanelSurface::Terminal(terminal_id)]
        );
        assert_eq!(restored.active_surface, Some(0));
        assert!(!restored.file_tree_visible);
        assert_eq!(restored.file_tree_width, 248.0);
    }

    #[test]
    fn tab_scroll_fades_only_show_toward_hidden_content() {
        assert_eq!(
            tab_scroll_fade_visibility(px(0.0), px(120.0)),
            (false, true)
        );
        assert_eq!(
            tab_scroll_fade_visibility(px(-40.0), px(120.0)),
            (true, true)
        );
        assert_eq!(
            tab_scroll_fade_visibility(px(-120.0), px(120.0)),
            (true, false)
        );
        assert_eq!(tab_scroll_fade_visibility(px(0.0), px(0.0)), (false, false));
    }

    #[test]
    fn selected_tab_offset_clears_fade_overlays() {
        assert_eq!(
            fade_safe_tab_offset(
                px(-100.0),
                px(300.0),
                px(90.0),
                px(190.0),
                px(0.0),
                px(300.0),
            ),
            px(-66.0)
        );
        assert_eq!(
            fade_safe_tab_offset(
                px(-100.0),
                px(324.0),
                px(300.0),
                px(400.0),
                px(0.0),
                px(300.0),
            ),
            px(-124.0)
        );
        assert_eq!(
            fade_safe_tab_offset(px(0.0), px(0.0), px(0.0), px(100.0), px(0.0), px(300.0),),
            px(0.0)
        );
    }

    #[test]
    fn markdown_preview_selection_only_copies_visible_active_markdown_file() {
        use crate::md::selection::{Selection, TextKey};

        let mut selection: Selection = Selection::default();
        selection.begin_with_span(
            TextKey::new("file-preview-docs/README.md", 0),
            "Selected heading".into(),
            0..16,
        );
        let file_surface = RightPanelSurface::File("docs/README.md".into());
        let files_surface = RightPanelSurface::Files;
        let diff_surface = RightPanelSurface::Diff;
        let code_surface = RightPanelSurface::File("src/main.rs".into());
        let attachment = AttachmentFile::for_preview(
            Path::new("/tmp/notes.md"),
            Some("waku-attachment:notes"),
            "notes.md",
            false,
            false,
        )
        .expect("attachment fixture");
        let attachment_path = attachment.editor_path();
        let attachment_surface = RightPanelSurface::AttachmentFile(attachment);

        assert_eq!(
            selected_markdown_preview_text(
                true,
                true,
                Some(&file_surface),
                None,
                &selection,
                |_| false,
            ),
            Some("Selected heading".to_owned())
        );
        assert_eq!(
            selected_markdown_preview_text(
                true,
                true,
                Some(&files_surface),
                Some("docs/README.md"),
                &selection,
                |_| false,
            ),
            Some("Selected heading".to_owned())
        );
        assert_eq!(
            selected_markdown_preview_text(
                false,
                true,
                Some(&file_surface),
                None,
                &selection,
                |_| false,
            ),
            None
        );
        assert_eq!(
            selected_markdown_preview_text(
                true,
                false,
                Some(&file_surface),
                None,
                &selection,
                |_| false,
            ),
            None
        );
        assert_eq!(
            selected_markdown_preview_text(
                true,
                true,
                Some(&diff_surface),
                None,
                &selection,
                |_| false,
            ),
            None
        );
        assert_eq!(
            selected_markdown_preview_text(
                true,
                true,
                Some(&code_surface),
                None,
                &selection,
                |_| false,
            ),
            None
        );
        // A stale selection from a previous markdown file must not copy under another file.
        assert_eq!(
            selected_markdown_preview_text(
                true,
                true,
                Some(&files_surface),
                Some("docs/OTHER.md"),
                &selection,
                |_| false,
            ),
            None
        );

        let mut attachment_selection: Selection = Selection::default();
        attachment_selection.begin_with_span(
            TextKey::new(format!("file-preview-{attachment_path}"), 0),
            "Attachment text".into(),
            0..15,
        );
        assert_eq!(
            selected_markdown_preview_text(
                true,
                true,
                Some(&attachment_surface),
                None,
                &attachment_selection,
                |_| false,
            ),
            Some("Attachment text".to_owned())
        );
        assert_eq!(
            selected_markdown_preview_text(
                true,
                true,
                Some(&attachment_surface),
                None,
                &attachment_selection,
                |path| path == attachment_path,
            ),
            None
        );
    }

    #[test]
    fn pasted_text_preview_selection_copies_only_while_rendered_and_visible() {
        use crate::md::selection::{Selection, TextKey};

        let id = Uuid::new_v4();
        let mut selection: Selection = Selection::default();
        selection.begin_with_span(
            TextKey::new(format!("file-preview-{}", pasted_text_preview_key(id)), 0),
            "Pasted heading".into(),
            0..14,
        );
        let surface = RightPanelSurface::PastedText {
            id,
            name: "notes".into(),
            text: "# Pasted heading".into(),
        };
        let other = RightPanelSurface::PastedText {
            id: Uuid::new_v4(),
            name: "other".into(),
            text: "other".into(),
        };

        assert_eq!(
            selected_pasted_text_preview_text(true, Some(&surface), |_| false, &selection),
            Some("Pasted heading".to_owned())
        );
        assert_eq!(
            selected_pasted_text_preview_text(false, Some(&surface), |_| false, &selection),
            None
        );
        assert_eq!(
            selected_pasted_text_preview_text(true, Some(&surface), |_| true, &selection),
            None
        );
        assert_eq!(
            selected_pasted_text_preview_text(true, Some(&other), |_| false, &selection),
            None
        );
    }

    #[gpui::test]
    fn markdown_preview_mouse_selection_copies_via_shortcut_and_menu_action(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::md::render::{
            Ctx as MarkdownCtx, MarkdownView, Metrics as MarkdownMetrics,
            Palette as MarkdownPalette, frame_reset, install_selection_input, markdown,
        };

        struct PreviewCopyHarness {
            composer: Entity<TextInput>,
            markdown: MarkdownView,
            selection: TranscriptSelection,
        }

        impl PreviewCopyHarness {
            fn copy_selected(&self, cx: &mut Context<Self>) -> bool {
                let Some(text) = self.selection.selection.borrow().selected_text() else {
                    return false;
                };
                cx.write_to_clipboard(ClipboardItem::new_string(text));
                true
            }
        }

        impl Render for PreviewCopyHarness {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let theme = Theme::current(cx);
                let palette = MarkdownPalette::from_theme(&theme);
                let ctx = MarkdownCtx::new(
                    "file-preview-README.md",
                    &palette,
                    MarkdownMetrics::BODY,
                    self.selection.clone(),
                );
                let selection_input = {
                    let selection = self.selection.clone();
                    canvas(
                        |_, _, _| (),
                        move |_, _, window, _| install_selection_input(window, &selection),
                    )
                    .absolute()
                    .w(px(0.0))
                    .h(px(0.0))
                };
                div()
                    .key_context("Raku")
                    .size_full()
                    .flex()
                    .flex_col()
                    .on_action(cx.listener(|this, _: &CopySelection, _, cx| {
                        if !this.copy_selected(cx) {
                            cx.propagate();
                        }
                    }))
                    .on_action(cx.listener(|this, _: &crate::input::Copy, _, cx| {
                        if !this.copy_selected(cx) {
                            cx.propagate();
                        }
                    }))
                    .child(self.composer.clone())
                    .child(
                        div()
                            .id("file-preview-README.md")
                            .flex_1()
                            .child(frame_reset(self.selection.clone()))
                            .children(markdown(&self.markdown, &ctx)),
                    )
                    .child(selection_input)
            }
        }

        cx.update(|cx| {
            crate::theme::init(cx);
            crate::input::init(cx);
            cx.bind_keys([gpui::KeyBinding::new(
                "secondary-c",
                CopySelection,
                Some("Raku"),
            )]);
        });
        let selection = TranscriptSelection::default();
        let mut markdown_view = MarkdownView::new();
        markdown_view.set_text("Copyable preview paragraph.", false);
        let (harness, cx) = cx.add_window_view(|window, cx| PreviewCopyHarness {
            // Pinned focused through the preview click, so the test covers the
            // harder case: copy must reach the preview even while a field
            // that could claim `cmd-c` still holds focus.
            composer: cx.new(|cx| TextInput::new(window, cx).keep_focus_on_outside_click()),
            markdown: markdown_view,
            selection: selection.clone(),
        });
        let composer = cx.read_entity(&harness, |harness, _| harness.composer.clone());
        cx.update(|window, cx| window.focus(&composer.read(cx).focus_handle(cx), cx));
        cx.run_until_parked();

        let target = {
            let registry = selection.registry.borrow();
            let entry = registry.entries().first().expect("rendered markdown entry");
            crate::md::render::text_range_bounds(&entry.geometry, &(0..1))[0].center()
        };
        cx.update(|window, cx| {
            window.dispatch_event(
                gpui::PlatformInput::MouseDown(MouseDownEvent {
                    button: MouseButton::Left,
                    position: target,
                    modifiers: gpui::Modifiers::none(),
                    click_count: 3,
                    first_mouse: false,
                }),
                cx,
            );
            window.dispatch_event(
                gpui::PlatformInput::MouseUp(MouseUpEvent {
                    button: MouseButton::Left,
                    position: target,
                    modifiers: gpui::Modifiers::none(),
                    click_count: 3,
                }),
                cx,
            );
        });
        cx.run_until_parked();

        cx.simulate_keystrokes("secondary-c");
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some("Copyable preview paragraph.".to_owned())
        );

        cx.write_to_clipboard(ClipboardItem::new_string("cleared".to_owned()));
        cx.dispatch_action(crate::input::Copy);
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some("Copyable preview paragraph.".to_owned())
        );
    }

    #[gpui::test]
    fn markdown_preview_right_click_menu_has_copy_item_bounds(cx: &mut gpui::TestAppContext) {
        use crate::md::render::{
            Ctx as MarkdownCtx, MarkdownView, Metrics as MarkdownMetrics,
            Palette as MarkdownPalette, frame_reset, install_selection_input, markdown,
        };
        use crate::ui::menu::{ContextMenuHandle, MenuItem, context_menu};

        struct RightClickPreviewHarness {
            markdown: MarkdownView,
            selection: TranscriptSelection,
            menu: ContextMenuHandle,
            scroll: ScrollHandle,
        }

        impl Render for RightClickPreviewHarness {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let theme = Theme::current(cx);
                let palette = MarkdownPalette::from_theme(&theme);
                let ctx = MarkdownCtx::new(
                    "file-preview-README.md",
                    &palette,
                    MarkdownMetrics::BODY,
                    self.selection.clone(),
                )
                .with_context_menu(self.menu.clone());
                let selection_input = {
                    let selection = self.selection.clone();
                    canvas(
                        |_, _, _| (),
                        move |_, _, window, _| install_selection_input(window, &selection),
                    )
                    .absolute()
                    .w(px(0.0))
                    .h(px(0.0))
                };
                let menu_selection = self.selection.clone();
                let scroll = div()
                    .id("file-preview-README.md")
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .child(frame_reset(self.selection.clone()))
                    .child(
                        div()
                            .px(px(16.0))
                            .pt(px(14.0))
                            .pb(px(24.0))
                            .children(markdown(&self.markdown, &ctx)),
                    );
                let preview = context_menu(
                    div().size_full().child(scroll),
                    "file-preview-menu-README.md",
                    &self.menu,
                    move |_| {
                        let Some(selected) = menu_selection.selection.borrow().selected_text()
                        else {
                            return Vec::new();
                        };
                        vec![MenuItem::new(tr!("menu.copy"), move |_, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(selected.clone()));
                        })]
                    },
                );
                div().size_full().flex().flex_col().child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .relative()
                        .child(preview)
                        .child(selection_input),
                )
            }
        }

        cx.update(|cx| {
            crate::theme::init(cx);
            crate::ui::menu::init(cx);
        });
        let selection = TranscriptSelection::default();
        let mut markdown_view = MarkdownView::new();
        markdown_view.set_text("Copyable preview paragraph.", false);
        let menu = cx.update(ContextMenuHandle::new);
        let (harness, cx) = cx.add_window_view(|_, _| RightClickPreviewHarness {
            markdown: markdown_view,
            selection: selection.clone(),
            menu: menu.clone(),
            scroll: ScrollHandle::new(),
        });
        cx.run_until_parked();

        let target = {
            let registry = selection.registry.borrow();
            let entry = registry.entries().first().expect("rendered markdown entry");
            crate::md::render::text_range_bounds(&entry.geometry, &(0..1))[0].center()
        };
        cx.update(|window, cx| {
            window.dispatch_event(
                gpui::PlatformInput::MouseDown(MouseDownEvent {
                    button: MouseButton::Left,
                    position: target,
                    modifiers: gpui::Modifiers::none(),
                    click_count: 3,
                    first_mouse: false,
                }),
                cx,
            );
            window.dispatch_event(
                gpui::PlatformInput::MouseUp(MouseUpEvent {
                    button: MouseButton::Left,
                    position: target,
                    modifiers: gpui::Modifiers::none(),
                    click_count: 3,
                }),
                cx,
            );
        });
        cx.run_until_parked();
        assert_eq!(
            selection.selection.borrow().selected_text().as_deref(),
            Some("Copyable preview paragraph.")
        );

        cx.simulate_mouse_down(target, MouseButton::Right, gpui::Modifiers::none());
        cx.simulate_mouse_up(target, MouseButton::Right, gpui::Modifiers::none());
        cx.run_until_parked();

        assert!(menu.is_open());
        let menu_bounds = cx.debug_bounds("MENU_ROOT").expect("context menu bounds");
        assert!(
            menu_bounds.size.height > px(20.0),
            "expected non-empty menu height, got {menu_bounds:?}"
        );

        let copy_target = menu_bounds.center();
        cx.simulate_click(copy_target, gpui::Modifiers::none());
        cx.run_until_parked();
        assert!(!menu.is_open());
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some("Copyable preview paragraph.".to_owned())
        );
        assert!(
            cx.debug_bounds("MENU_ROOT").is_none(),
            "context menu must disappear after clicking Copy"
        );
        let _ = harness;
    }

    #[gpui::test]
    fn cached_markdown_preview_dismisses_context_menu_after_copy(cx: &mut gpui::TestAppContext) {
        use crate::md::render::{
            Ctx as MarkdownCtx, MarkdownView, Metrics as MarkdownMetrics,
            Palette as MarkdownPalette, frame_reset, install_selection_input, markdown,
        };
        use crate::ui::menu::{ContextMenuHandle, MenuItem, context_menu};

        struct InnerPane {
            markdown: MarkdownView,
            selection: TranscriptSelection,
            menu: ContextMenuHandle,
            scroll: ScrollHandle,
        }

        impl Render for InnerPane {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let theme = Theme::current(cx);
                let palette = MarkdownPalette::from_theme(&theme);
                let ctx = MarkdownCtx::new(
                    "file-preview-README.md",
                    &palette,
                    MarkdownMetrics::BODY,
                    self.selection.clone(),
                )
                .with_context_menu(self.menu.clone());
                let selection_input = {
                    let selection = self.selection.clone();
                    canvas(
                        |_, _, _| (),
                        move |_, _, window, _| install_selection_input(window, &selection),
                    )
                    .absolute()
                    .w(px(0.0))
                    .h(px(0.0))
                };
                let menu_selection = self.selection.clone();
                let scroll = div()
                    .id("file-preview-README.md")
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .child(frame_reset(self.selection.clone()))
                    .child(
                        div()
                            .px(px(16.0))
                            .pt(px(14.0))
                            .pb(px(24.0))
                            .children(markdown(&self.markdown, &ctx)),
                    );
                let preview = context_menu(
                    div().size_full().child(scroll),
                    "file-preview-menu-README.md",
                    &self.menu,
                    move |_| {
                        let Some(selected) = menu_selection.selection.borrow().selected_text()
                        else {
                            return Vec::new();
                        };
                        vec![MenuItem::new(tr!("menu.copy"), move |_, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(selected.clone()));
                        })]
                    },
                );
                div().size_full().flex().flex_col().child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .relative()
                        .child(preview)
                        .child(selection_input),
                )
            }
        }

        struct OuterWindow {
            pane: Entity<InnerPane>,
        }

        impl Render for OuterWindow {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size_full().child(
                    self.pane
                        .clone()
                        .cached(gpui::StyleRefinement::default().size_full()),
                )
            }
        }

        cx.update(|cx| {
            crate::theme::init(cx);
            crate::ui::menu::init(cx);
        });
        let selection = TranscriptSelection::default();
        let mut markdown_view = MarkdownView::new();
        markdown_view.set_text("Copyable preview paragraph.", false);
        let menu = cx.update(ContextMenuHandle::new);
        let (harness, cx) = cx.add_window_view(|_, cx| {
            let pane = cx.new(|_| InnerPane {
                markdown: markdown_view,
                selection: selection.clone(),
                menu: menu.clone(),
                scroll: ScrollHandle::new(),
            });
            OuterWindow { pane }
        });
        let pane = cx.read_entity(&harness, |outer, _| outer.pane.clone());
        let _ = pane;
        cx.run_until_parked();

        let target = {
            let registry = selection.registry.borrow();
            let entry = registry.entries().first().expect("rendered markdown entry");
            crate::md::render::text_range_bounds(&entry.geometry, &(0..1))[0].center()
        };
        cx.update(|window, cx| {
            window.dispatch_event(
                gpui::PlatformInput::MouseDown(MouseDownEvent {
                    button: MouseButton::Left,
                    position: target,
                    modifiers: gpui::Modifiers::none(),
                    click_count: 3,
                    first_mouse: false,
                }),
                cx,
            );
            window.dispatch_event(
                gpui::PlatformInput::MouseUp(MouseUpEvent {
                    button: MouseButton::Left,
                    position: target,
                    modifiers: gpui::Modifiers::none(),
                    click_count: 3,
                }),
                cx,
            );
        });
        cx.run_until_parked();

        cx.simulate_mouse_down(target, MouseButton::Right, gpui::Modifiers::none());
        cx.simulate_mouse_up(target, MouseButton::Right, gpui::Modifiers::none());
        cx.run_until_parked();

        let menu_bounds = cx.debug_bounds("MENU_ROOT").expect("context menu bounds");
        cx.simulate_click(menu_bounds.center(), gpui::Modifiers::none());
        cx.run_until_parked();

        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some("Copyable preview paragraph.".to_owned())
        );
        assert!(
            cx.debug_bounds("MENU_ROOT").is_none(),
            "cached pane context menu must disappear after clicking Copy"
        );
    }

    fn menu_item_labels(items: &[MenuItem]) -> Vec<Option<String>> {
        items
            .iter()
            .map(|item| match item {
                MenuItem::Entry { label, .. } => Some(label.to_string()),
                MenuItem::Separator => None,
                MenuItem::Submenu { label, .. } => Some(label.to_string()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn markdown_preview_menu_items_include_copy_add_to_chat_and_conditional_side_chat() {
        let selection = TranscriptSelection::default();
        let with_side_chat = markdown_preview_menu_items(
            "docs/plan.md".into(),
            "Key takeaway".into(),
            true,
            selection.clone(),
            WeakEntity::new_invalid(),
        );
        assert_eq!(
            menu_item_labels(&with_side_chat),
            vec![
                Some(tr!("menu.copy")),
                None,
                Some(tr!("common.add_to_chat")),
                Some(tr!("side_chat.menu_item")),
            ]
        );

        let without_side_chat = markdown_preview_menu_items(
            "docs/plan.md".into(),
            "Key takeaway".into(),
            false,
            selection,
            WeakEntity::new_invalid(),
        );
        assert_eq!(
            menu_item_labels(&without_side_chat),
            vec![
                Some(tr!("menu.copy")),
                None,
                Some(tr!("common.add_to_chat")),
            ]
        );
    }

    #[test]
    fn csv_visible_columns_cover_only_the_viewport_plus_overscan() {
        let offsets = csv_column_offsets(&[100.0; 128]);
        assert_eq!(offsets.len(), 129);
        assert_eq!(csv_visible_columns(&offsets, 0.0, 300.0), 0..4);
        assert_eq!(csv_visible_columns(&offsets, 1048.0, 300.0), 9..14);
        assert_eq!(csv_visible_columns(&offsets, 1e6, 300.0), 127..128);
        assert_eq!(
            csv_visible_columns(&csv_column_offsets(&[]), 0.0, 300.0),
            0..0
        );
        // Not laid out yet: a wide fallback viewport, never every column.
        assert_eq!(csv_visible_columns(&offsets, 0.0, 0.0).end, 21);
    }

    #[test]
    fn csv_cell_menu_items_include_copy_and_annotation_actions() {
        let headers = vec!["Name".to_owned(), "Score".to_owned()];
        let row = vec!["Alice".to_owned(), "99".to_owned()];
        let with_side_chat = csv_cell_menu_items(
            "results.csv".into(),
            1,
            Some("99".into()),
            &headers,
            &row,
            true,
            WeakEntity::new_invalid(),
        );
        assert_eq!(
            menu_item_labels(&with_side_chat),
            vec![
                Some(tr!("files.copy_cell")),
                Some(tr!("files.copy_row")),
                None,
                Some(tr!("common.add_to_chat")),
                Some(tr!("side_chat.menu_item")),
            ]
        );

        let without_side_chat = csv_cell_menu_items(
            "results.csv".into(),
            1,
            Some("99".into()),
            &headers,
            &row,
            false,
            WeakEntity::new_invalid(),
        );
        assert_eq!(
            menu_item_labels(&without_side_chat),
            vec![
                Some(tr!("files.copy_cell")),
                Some(tr!("files.copy_row")),
                None,
                Some(tr!("common.add_to_chat")),
            ]
        );

        let gutter_only = csv_cell_menu_items(
            "results.csv".into(),
            1,
            None,
            &headers,
            &row,
            true,
            WeakEntity::new_invalid(),
        );
        assert_eq!(
            menu_item_labels(&gutter_only),
            vec![
                Some(tr!("files.copy_row")),
                None,
                Some(tr!("common.add_to_chat")),
                Some(tr!("side_chat.menu_item")),
            ]
        );
    }

    #[test]
    fn active_webview_id_tracks_html_and_pdf_preview_visibility() {
        let html_id = Uuid::new_v4();
        let pdf_id = Uuid::new_v4();
        let browser_id = Uuid::new_v4();
        let html_surface = RightPanelSurface::File("report.html".into());
        let pdf_surface = RightPanelSurface::File("paper.pdf".into());
        let files_surface = RightPanelSurface::Files;
        let diff_surface = RightPanelSurface::Diff;
        let browser_surface = RightPanelSurface::Browser(browser_id);
        let pdf_attachment = AttachmentFile::for_preview(
            Path::new("/daemon/brief.pdf"),
            Some("waku-attachment:brief"),
            "brief.pdf",
            false,
            false,
        )
        .unwrap();
        let pdf_attachment_path = pdf_attachment.editor_path();
        let pdf_attachment_surface = RightPanelSurface::AttachmentFile(pdf_attachment);

        assert_eq!(
            active_webview_id_for_state(true, false, Some(&html_surface), None, |display, _| {
                file_webview_id_if_active(display, true, false, 1, false, Some(html_id))
            }),
            Some(html_id)
        );
        // Switching HTML to source mode hides its native WebView.
        assert_eq!(
            active_webview_id_for_state(true, false, Some(&html_surface), None, |display, _| {
                file_webview_id_if_active(display, false, false, 1, false, Some(html_id))
            }),
            None
        );
        // Hidden or sliding right panel always hides native WebViews.
        assert_eq!(
            active_webview_id_for_state(false, false, Some(&html_surface), None, |display, _| {
                file_webview_id_for_test(display, html_id)
            }),
            None
        );
        assert_eq!(
            active_webview_id_for_state(true, true, Some(&pdf_surface), None, |display, _| {
                file_webview_id_if_active(display, true, false, 1, true, Some(pdf_id))
            }),
            None
        );
        // Active PDF inside Files tab and attachment PDF tab both expose their WebView.
        assert_eq!(
            active_webview_id_for_state(
                true,
                false,
                Some(&files_surface),
                Some("paper.pdf"),
                |display, _| file_webview_id_if_active(display, true, false, 1, true, Some(pdf_id))
            ),
            Some(pdf_id)
        );
        assert_eq!(
            active_webview_id_for_state(
                true,
                false,
                Some(&pdf_attachment_surface),
                None,
                |display, editor_path| {
                    assert_eq!(editor_path, pdf_attachment_path);
                    file_webview_id_if_active(display, true, false, 1, true, Some(pdf_id))
                }
            ),
            Some(pdf_id)
        );
        // Unrelated tabs return None; Browser tabs return their own id.
        assert_eq!(
            active_webview_id_for_state(true, false, Some(&diff_surface), None, |_, _| Some(
                html_id
            )),
            None
        );
        assert_eq!(
            active_webview_id_for_state(true, false, Some(&browser_surface), None, |_, _| Some(
                html_id
            )),
            Some(browser_id)
        );
    }

    fn file_webview_id_for_test(display_path: &str, id: Uuid) -> Option<Uuid> {
        file_webview_id_if_active(display_path, true, false, 1, true, Some(id))
    }

    #[gpui::test]
    fn csv_table_list_renders_and_scrolls_inside_horizontal_scroll(cx: &mut gpui::TestAppContext) {
        struct CsvScrollHarness {
            list_state: ListState,
            h_scroll: ScrollHandle,
        }

        impl Render for CsvScrollHarness {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let total_width = 900.0;
                div().size_full().flex().flex_col().child(
                    div()
                        .id("csv-h-scroll-test")
                        .flex_1()
                        .min_h_0()
                        .overflow_x_scroll()
                        .track_scroll(&self.h_scroll)
                        .child(
                            div()
                                .min_w_full()
                                .w(px(total_width))
                                .h_full()
                                .flex()
                                .flex_col()
                                .child(
                                    div()
                                        .id("csv-header-test")
                                        .h(px(34.0))
                                        .flex_none()
                                        .child("Header"),
                                )
                                .child(
                                    div().flex_1().min_h_0().w_full().child(
                                        list(self.list_state.clone(), |index, _, _| {
                                            div()
                                                .id(SharedString::from(format!("csv-row-{index}")))
                                                .debug_selector(move || format!("csv-row-{index}"))
                                                .h(px(32.0))
                                                .w_full()
                                                .child(format!("Row {index}"))
                                                .into_any_element()
                                        })
                                        .size_full(),
                                    ),
                                ),
                        ),
                )
            }
        }

        let list_state = ListState::new(100, gpui::ListAlignment::Top, px(32.0));
        list_state.reset_with_uniform_height(100, px(32.0));
        let (harness, cx) = cx.add_window_view(|_, _| CsvScrollHarness {
            list_state: list_state.clone(),
            h_scroll: ScrollHandle::new(),
        });
        cx.run_until_parked();

        let first_row = cx.debug_bounds("csv-row-0").expect("first csv row bounds");
        assert_eq!(first_row.size.height, px(32.0));

        // Scroll vertically inside the horizontally-scrollable table wrapper.
        let target = first_row.center();
        cx.simulate_event(gpui::ScrollWheelEvent {
            position: target,
            delta: gpui::ScrollDelta::Pixels(point(px(0.0), px(-160.0))),
            ..Default::default()
        });
        cx.run_until_parked();

        let scroll_top = cx.read_entity(&harness, |view, _| view.list_state.logical_scroll_top());
        assert!(
            scroll_top.item_ix > 0 || scroll_top.offset_in_item > px(0.0),
            "vertical wheel over list inside overflow_x_scroll should scroll rows: {scroll_top:?}"
        );
    }
}

impl Raku {
    pub(super) fn open_transcript_link(&mut self, target: &str, cx: &mut Context<Self>) -> bool {
        if side_chat::side_chat_link_target(target).is_some() {
            // Routed with a window by the markdown link handler.
            return true;
        }
        match transcript_link_route(target, self.selected_workspace_path()) {
            TranscriptLinkRoute::ProjectFile(relative_path) => {
                self.open_right_panel_surface(RightPanelSurface::Files, cx);
                self.open_right_panel_file(relative_path, cx);
            }
            TranscriptLinkRoute::Finder(path) => {
                crate::platform::reveal_in_file_manager(&path, cx);
            }
            TranscriptLinkRoute::External => return false,
        }
        true
    }

    /// Open a path a tool reported, from an activity in the transcript.
    ///
    /// Providers name a changed file however they like — absolute, or relative
    /// to the session's workspace — so resolve it before routing. Inside the
    /// workspace it opens in the file viewer; anywhere else it goes to the file
    /// manager, the same split a file link in the transcript takes.
    pub(super) fn open_activity_file(&mut self, path: &str, cx: &mut Context<Self>) {
        let path = Path::new(path.trim());
        let resolved = if path.is_absolute() {
            path.to_path_buf()
        } else if let Some(workspace) = self.selected_workspace_path() {
            workspace.join(path)
        } else {
            return;
        };
        self.open_transcript_link(&resolved.to_string_lossy(), cx);
    }

    pub(super) fn store_selected_right_panel_state(&mut self) {
        let Some(session_id) = self.state.selected_session else {
            return;
        };
        let state = self.take_active_right_panel_state();
        self.right_panel_session_states.insert(session_id, state);
    }

    pub(super) fn restore_right_panel_state(&mut self, session_id: Uuid, cx: &mut Context<Self>) {
        let state = RightPanelSessionState::take_or_closed(
            &mut self.right_panel_session_states,
            session_id,
        );
        self.replace_active_right_panel_state(state);
        self.sync_right_panel_diff_tree_rows(cx);
        // A read in flight when this session was switched away from had its
        // result dropped, and the flag it left behind would stop the editor
        // ever asking again. Clear it and read afresh, which also picks up
        // edits made while another session was on screen.
        // Leave `preview_epoch` alone: the embedded WebViews survived the
        // switch, and reloading them would throw away scroll and page state.
        // A fresh read bumps it if the file actually changed.
        for editor in self.right_panel_file_editors.values_mut() {
            editor.reading = false;
        }
        // The find bar pointed into the editors that were just swapped out;
        // its match list means nothing here, and restored editors may carry
        // washes stored mid-search.
        self.reset_file_search_for_session(cx);
        self.reload_clean_right_panel_file_editors(cx);
        self.state.right_panel_visible = self.right_panel_visible;
        if self.active_right_panel_surface() == Some(&RightPanelSurface::Diff) {
            self.refresh_right_panel_diff(cx);
        }
        if matches!(
            self.active_right_panel_surface(),
            Some(RightPanelSurface::Files | RightPanelSurface::File(_))
        ) {
            self.refresh_right_panel_working_tree(cx);
        }
        self.ensure_right_panel_terminals(cx);
        self.retain_right_panel_browsers();
        if self.right_panel_visible {
            self.request_active_terminal_focus();
            self.request_active_browser_focus();
        }
    }

    pub(super) fn remove_right_panel_session_state(&mut self, session_id: Uuid) {
        let state = if self.state.selected_session == Some(session_id) {
            let state = self.take_active_right_panel_state();
            self.replace_active_right_panel_state(RightPanelSessionState::empty(false));
            Some(state)
        } else {
            self.right_panel_session_states.remove(&session_id)
        };
        if let Some(state) = state {
            for surface in &state.surfaces {
                if let Some(terminal_id) = surface.terminal_id() {
                    self.right_panel_terminals.remove(&terminal_id);
                }
                if let Some(browser_id) = surface.browser_id() {
                    self.right_panel_browsers.remove(&browser_id);
                }
            }
            for editor in state.file_editors.values() {
                if let Some(browser_id) = editor.webview_id {
                    self.right_panel_browsers.remove(&browser_id);
                }
            }
        }
    }

    fn take_active_right_panel_state(&mut self) -> RightPanelSessionState {
        RightPanelSessionState {
            visible: self.right_panel_visible,
            surfaces: std::mem::take(&mut self.right_panel_surfaces),
            active_surface: self.right_panel_active_surface.take(),
            tabs_scroll_handle: std::mem::replace(
                &mut self.right_panel_tabs_scroll_handle,
                ScrollHandle::new(),
            ),
            pending_tab_reveal: self.right_panel_pending_tab_reveal.take(),
            expanded_paths: std::mem::take(&mut self.right_panel_expanded_paths),
            files_selected_path: self.right_panel_files_selected_path.take(),
            file_tree_visible: self.right_panel_file_tree_visible,
            file_tree_width: self.right_panel_file_tree_width,
            file_editors: std::mem::take(&mut self.right_panel_file_editors),
            diff_source: self.right_panel_diff_source,
            diff_snapshot: self.right_panel_diff_snapshot.take(),
            diff_selected_file: self.right_panel_diff_selected_file.take(),
            diff_expanded_paths: std::mem::take(&mut self.right_panel_diff_expanded_paths),
        }
    }

    fn replace_active_right_panel_state(&mut self, state: RightPanelSessionState) {
        self.right_panel_files_filter_generation =
            self.right_panel_files_filter_generation.wrapping_add(1);
        self.right_panel_filtered_working_tree = None;
        self.right_panel_files_filter_collapsed_paths.clear();
        self.navigation.show_during_review = false;
        self.right_panel_visible = state.visible;
        self.right_panel_surfaces = state.surfaces;
        self.right_panel_active_surface = state.active_surface;
        self.right_panel_tabs_scroll_handle = state.tabs_scroll_handle;
        self.right_panel_pending_tab_reveal = state.pending_tab_reveal;
        self.right_panel_expanded_paths = state.expanded_paths;
        self.right_panel_files_selected_path = state.files_selected_path;
        self.right_panel_file_tree_visible = state.file_tree_visible;
        self.right_panel_file_tree_width = state.file_tree_width;
        self.right_panel_file_editors = state.file_editors;
        self.right_panel_diff_generation = self.right_panel_diff_generation.wrapping_add(1);
        self.right_panel_diff_selection.clear();
        self.right_panel_diff_source = state.diff_source;
        self.right_panel_diff_snapshot = state.diff_snapshot;
        self.right_panel_diff_loading = false;
        self.right_panel_diff_error = None;
        self.right_panel_diff_selected_file = state.diff_selected_file;
        self.right_panel_diff_expanded_paths = state.diff_expanded_paths;
        self.right_panel_diff_tree_cursor = None;
        self.right_panel_diff_tree_rows.borrow_mut().clear();
        self.right_panel_diff_tree_list_state.reset(0);
        let line_count = self
            .right_panel_diff_snapshot
            .as_ref()
            .map_or(0, |snapshot| snapshot.lines.len());
        self.right_panel_diff_list_state.reset(line_count);
    }

    fn reveal_right_panel_tab(&mut self, index: usize) {
        self.right_panel_pending_tab_reveal = Some(index);
        self.right_panel_tabs_scroll_handle.scroll_to_item(index);
    }

    pub(super) fn active_right_panel_surface(&self) -> Option<&RightPanelSurface> {
        self.right_panel_active_surface
            .and_then(|index| self.right_panel_surfaces.get(index))
    }

    fn right_panel_files_are_active(&self) -> bool {
        self.right_panel_visible
            && matches!(
                self.active_right_panel_surface(),
                Some(
                    RightPanelSurface::Files
                        | RightPanelSurface::File(_)
                        | RightPanelSurface::AttachmentFile(_)
                        | RightPanelSurface::PastedText { .. }
                )
            )
    }

    fn toggle_right_panel_files(&mut self, cx: &mut Context<Self>) {
        if self.right_panel_files_are_active() {
            self.set_right_panel_visible(false, cx);
        } else {
            self.open_right_panel_surface(RightPanelSurface::Files, cx);
        }
    }

    pub(super) fn request_active_terminal_focus(&mut self) {
        self.right_panel_pending_terminal_focus = self
            .active_right_panel_surface()
            .and_then(RightPanelSurface::terminal_id);
    }

    pub(super) fn request_active_browser_focus(&mut self) {
        self.right_panel_pending_browser_focus = self
            .active_right_panel_surface()
            .and_then(RightPanelSurface::browser_id);
    }

    /// The file the active editor surface is showing, whether via a File tab
    /// or the Files browser's selection — regardless of whether the panel is
    /// currently visible, which is a per-caller decision: save works on a
    /// hidden panel, find does not.
    pub(super) fn visible_right_panel_file_path(&self) -> Option<String> {
        match self.active_right_panel_surface() {
            Some(RightPanelSurface::Files) => self.right_panel_files_selected_path.clone(),
            Some(RightPanelSurface::File(path)) => Some(path.clone()),
            Some(RightPanelSurface::AttachmentFile(attachment)) => Some(attachment.editor_path()),
            _ => None,
        }
    }

    /// Text selected in the active file's rendered markdown preview.
    ///
    /// The preview's selection registry is only reset while the preview
    /// paints, so a hidden tab keeps its last selection. Gate on the surface
    /// actually on screen instead of copying text the reader cannot see.
    pub(super) fn markdown_preview_selected_text(&self) -> Option<String> {
        let selection = self.file_preview_selection.selection.borrow();
        if let Some(text) = selected_pasted_text_preview_text(
            self.right_panel_visible,
            self.active_right_panel_surface(),
            |id| self.pasted_text_plain.contains(&id),
            &selection,
        ) {
            return Some(text);
        }
        selected_markdown_preview_text(
            self.right_panel_visible,
            self.state.markdown_preview,
            self.active_right_panel_surface(),
            self.right_panel_files_selected_path.as_deref(),
            &selection,
            |editor_path| {
                self.right_panel_file_editors
                    .get(editor_path)
                    .is_some_and(|editor| editor.reading && editor.attachment.is_some())
            },
        )
    }

    fn right_panel_file_is_dirty(&self, relative_path: &str) -> bool {
        self.right_panel_file_editors
            .get(relative_path)
            .is_some_and(|editor| editor.dirty)
    }

    fn right_panel_surface_is_dirty(&self, surface: &RightPanelSurface) -> bool {
        match surface {
            RightPanelSurface::Files => self
                .right_panel_files_selected_path
                .as_deref()
                .is_some_and(|path| self.right_panel_file_is_dirty(path)),
            RightPanelSurface::File(path) => self.right_panel_file_is_dirty(path),
            _ => false,
        }
    }

    fn ensure_initial_right_panel_file_editor_width(&mut self) {
        if !self
            .right_panel_file_editors
            .values()
            .any(|editor| editor.attachment.is_none())
        {
            self.right_panel_width = widened_panel_width_for_file_editor(
                self.right_panel_width,
                self.right_panel_file_tree_width,
            );
        }
    }

    pub(super) fn open_right_panel_surface(
        &mut self,
        surface: RightPanelSurface,
        cx: &mut Context<Self>,
    ) {
        let reusable_index = reusable_surface_index(&self.right_panel_surfaces, &surface);
        if matches!(
            &surface,
            RightPanelSurface::Files | RightPanelSurface::File(_)
        ) {
            self.ensure_initial_right_panel_file_editor_width();
        }
        if surface == RightPanelSurface::Diff {
            if reusable_index.is_none() {
                self.right_panel_width = widened_panel_width_for_review(self.right_panel_width);
            }
            self.refresh_right_panel_diff(cx);
        }
        if matches!(
            surface,
            RightPanelSurface::Files | RightPanelSurface::File(_)
        ) {
            self.refresh_right_panel_working_tree(cx);
        }
        if let Some(terminal_id) = surface.terminal_id() {
            self.ensure_right_panel_terminal(terminal_id, cx);
        }
        // Browser views are created on the surface's first render, which has
        // the `Window` their webview must attach to.
        let index = match reusable_index {
            Some(index) => index,
            None => {
                self.right_panel_surfaces.push(surface);
                self.right_panel_surfaces.len() - 1
            }
        };
        self.right_panel_active_surface = Some(index);
        self.reveal_right_panel_tab(index);
        self.request_active_terminal_focus();
        self.request_active_browser_focus();
        self.set_right_panel_visible(true, cx);
        cx.notify();
    }

    pub(super) fn open_turn_diff(&mut self, turn_id: Uuid, cx: &mut Context<Self>) {
        let Some((session_id, turn_count)) = self.selected_session().and_then(|session| {
            session
                .turns
                .iter()
                .find(|turn| turn.id == turn_id)
                .map(|turn| (session.id, turn.turn_count))
        }) else {
            return;
        };
        self.right_panel_diff_source = ReviewDiffSource::LastTurn {
            session_id,
            turn_id,
            turn_count,
        };
        self.right_panel_diff_selection.clear();
        self.right_panel_diff_snapshot = None;
        self.right_panel_diff_selected_file = None;
        self.right_panel_diff_reveal_path = None;
        self.open_right_panel_surface(RightPanelSurface::Diff, cx);
    }

    /// Opens a turn's diff scrolled to one file. The diff loads off the UI
    /// thread, so the path is held until that snapshot lands.
    pub(super) fn open_turn_diff_file(
        &mut self,
        turn_id: Uuid,
        path: String,
        cx: &mut Context<Self>,
    ) {
        self.open_turn_diff(turn_id, cx);
        // `open_turn_diff` bails when the turn is gone; only arm the reveal
        // when it actually switched to this turn.
        if matches!(
            self.right_panel_diff_source,
            ReviewDiffSource::LastTurn { turn_id: source, .. } if source == turn_id
        ) {
            self.right_panel_diff_reveal_path = Some(path);
        }
    }

    fn release_unreferenced_file_webview(&mut self, editor_path: &str) {
        let still_open = self
            .right_panel_surfaces
            .iter()
            .any(|surface| match surface {
                RightPanelSurface::Files => {
                    self.right_panel_files_selected_path.as_deref() == Some(editor_path)
                }
                RightPanelSurface::File(path) => path == editor_path,
                RightPanelSurface::AttachmentFile(attachment) => {
                    attachment.editor_path() == editor_path
                }
                _ => false,
            });
        if !still_open && let Some(editor) = self.right_panel_file_editors.get_mut(editor_path) {
            if let Some(webview_id) = editor.webview_id.take() {
                self.right_panel_browsers.remove(&webview_id);
            }
            editor.webview_loaded_epoch = 0;
        }
    }

    fn open_right_panel_file(&mut self, relative_path: String, cx: &mut Context<Self>) {
        self.ensure_initial_right_panel_file_editor_width();
        let Some(active) = self.right_panel_active_surface else {
            self.open_right_panel_surface(RightPanelSurface::File(relative_path), cx);
            return;
        };
        match self.right_panel_surfaces.get(active).cloned() {
            Some(RightPanelSurface::Files) => {
                let dirty_file_would_be_replaced = self
                    .right_panel_files_selected_path
                    .as_deref()
                    .is_some_and(|current_path| {
                        current_path != relative_path
                            && self.right_panel_file_is_dirty(current_path)
                    });
                if dirty_file_would_be_replaced {
                    self.open_right_panel_surface(RightPanelSurface::File(relative_path), cx);
                    return;
                }

                let previous = self.right_panel_files_selected_path.replace(relative_path);
                if let Some(previous) = previous {
                    self.release_unreferenced_file_webview(&previous);
                }
                self.set_right_panel_visible(true, cx);
                cx.notify();
            }
            Some(RightPanelSurface::File(current_path)) => {
                if current_path == relative_path {
                    return;
                }
                if self.right_panel_file_is_dirty(&current_path) {
                    self.open_right_panel_surface(RightPanelSurface::File(relative_path), cx);
                    return;
                }

                let requested = RightPanelSurface::File(relative_path);
                if let Some(existing) =
                    reusable_surface_index(&self.right_panel_surfaces, &requested)
                {
                    self.right_panel_surfaces.remove(active);
                    let existing = if existing > active {
                        existing - 1
                    } else {
                        existing
                    };
                    self.right_panel_active_surface = Some(existing);
                    self.reveal_right_panel_tab(existing);
                } else {
                    self.right_panel_surfaces[active] = requested;
                    self.reveal_right_panel_tab(active);
                }
                self.release_unreferenced_file_webview(&current_path);
                self.set_right_panel_visible(true, cx);
                cx.notify();
            }
            _ => self.open_right_panel_surface(RightPanelSurface::File(relative_path), cx),
        }
    }

    /// Show a pasted text attachment in the right panel.
    ///
    /// The snippet's text travels with its chip, so this opens without an I/O
    /// pass; the read-only viewer is created on the surface's first render and
    /// kept per attachment, which is what lets a reopened tab keep its scroll
    /// position and text selection.
    pub(super) fn open_pasted_text(
        &mut self,
        id: Uuid,
        name: SharedString,
        text: SharedString,
        cx: &mut Context<Self>,
    ) {
        self.open_right_panel_surface(RightPanelSurface::PastedText { id, name, text }, cx);
    }

    pub(super) fn open_attachment_file(
        &mut self,
        attachment: AttachmentFile,
        cx: &mut Context<Self>,
    ) {
        self.open_right_panel_surface(RightPanelSurface::AttachmentFile(attachment), cx);
    }

    /// A previewed workspace file was deleted outside Raku. Return everything
    /// showing it to the default view: the Files surface drops its selection
    /// (back to its empty state), a dedicated tab becomes the Files surface or
    /// closes if one is already open, and the stale editor is discarded so a
    /// recreated file is read afresh.
    fn close_deleted_right_panel_file(&mut self, relative_path: &str, cx: &mut Context<Self>) {
        if self.right_panel_files_selected_path.as_deref() == Some(relative_path) {
            self.right_panel_files_selected_path = None;
        }
        let tab_indices = self
            .right_panel_surfaces
            .iter()
            .enumerate()
            .filter(|(_, surface)| matches!(surface, RightPanelSurface::File(path) if path == relative_path))
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        // From the back, so closing a tab never shifts one still to visit.
        for index in tab_indices.into_iter().rev() {
            if self
                .right_panel_surfaces
                .contains(&RightPanelSurface::Files)
            {
                self.close_right_panel_surface(index, cx);
            } else {
                self.right_panel_surfaces[index] = RightPanelSurface::Files;
            }
        }
        self.release_unreferenced_file_webview(relative_path);
        self.right_panel_file_editors.remove(relative_path);
        self.show_toast(tr!("files.file_deleted", path = relative_path));
        cx.notify();
    }

    pub(super) fn close_right_panel_surface(&mut self, index: usize, cx: &mut Context<Self>) {
        if index >= self.right_panel_surfaces.len() {
            return;
        }
        let closed = self.right_panel_surfaces.remove(index);
        if let Some(terminal_id) = closed.terminal_id() {
            self.right_panel_terminals.remove(&terminal_id);
        }
        if let Some(browser_id) = closed.browser_id() {
            self.right_panel_browsers.remove(&browser_id);
        }
        if let RightPanelSurface::PastedText { id, .. } = &closed {
            self.pasted_text_views.remove(id);
            self.pasted_text_plain.remove(id);
        }
        if let Some(editor_path) =
            closed.take_editor_path_on_close(&mut self.right_panel_files_selected_path)
        {
            self.release_unreferenced_file_webview(&editor_path);
        }
        self.right_panel_active_surface = if self.right_panel_surfaces.is_empty() {
            None
        } else {
            Some(match self.right_panel_active_surface {
                Some(active) if active > index => active - 1,
                Some(active) if active == index => index.saturating_sub(1),
                Some(active) => active.min(self.right_panel_surfaces.len() - 1),
                None => 0,
            })
        };
        if let Some(active) = self.right_panel_active_surface {
            self.reveal_right_panel_tab(active);
            self.request_active_terminal_focus();
            self.request_active_browser_focus();
        } else {
            self.right_panel_pending_tab_reveal = None;
            self.right_panel_pending_terminal_focus = None;
            self.right_panel_pending_browser_focus = None;
            self.set_right_panel_visible(false, cx);
        }
        cx.notify();
    }

    pub(super) fn close_window_or_right_panel_tab_action(
        &mut self,
        _: &CloseWindow,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(active) = self.right_panel_active_surface {
            self.close_right_panel_surface(active, cx);
            if self.right_panel_surfaces.is_empty() {
                let focus_handle = self.composer_focus(cx);
                window.focus(&focus_handle, cx);
            }
        } else {
            crate::platform::hide_window(window);
        }
    }

    pub(super) fn right_titlebar_controls_width(&self, window: &Window, cx: &App) -> f32 {
        let window_controls = self.client_window_controls_width(
            super::window_chrome::WindowControlSide::Right,
            window,
            cx,
        );
        if window_controls > 0.0 {
            RIGHT_TITLEBAR_INSET + window_controls
        } else {
            0.0
        }
    }

    /// Native window controls stay anchored to the window; workspace controls
    /// live in the main header, outside the right panel.
    pub(super) fn render_right_titlebar_controls(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<Stateful<Div>> {
        let width = self.right_titlebar_controls_width(window, cx);
        (width > 0.0).then(|| {
            div()
                .id("right-titlebar-controls")
                .absolute()
                .top_0()
                .right_0()
                .w(px(width))
                .h(px(48.0))
                .pr(px(RIGHT_TITLEBAR_INSET))
                .flex()
                .items_center()
                .children(self.render_client_window_controls(
                    super::window_chrome::WindowControlSide::Right,
                    window,
                    cx,
                ))
        })
    }

    pub(super) fn render_right_panel_toggle(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let theme = Theme::current(cx);
        let selected = self.right_panel_files_are_active();
        let focus = self.transcript_control_focus("toggle-right-panel", cx);
        div()
            .id("toggle-right-panel")
            .track_focus(&focus)
            .tab_index(0)
            .tab_stop(true)
            .size(px(RIGHT_PANEL_TOGGLE_SIZE))
            .flex_none()
            .rounded(px(7.0))
            .flex()
            .items_center()
            .justify_center()
            .cursor_default()
            .when(selected, |element| element.bg(theme.overlay_strong))
            .when(!selected, |element| {
                element.hover(|element| element.bg(theme.overlay))
            })
            .active(|element| element.bg(theme.overlay_strong))
            .focus_visible(|style| style.border_1().border_color(theme.accent))
            .child(icon("icons/folder.svg", RIGHT_PANEL_ICON_SIZE, theme.text))
            .tooltip(Tooltip::text(tr!("right_panel.files")))
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_click(cx.listener(|this, _, _, cx| {
                cx.stop_propagation();
                this.toggle_right_panel_files(cx);
            }))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if !event.keystroke.modifiers.modified()
                    && matches!(event.keystroke.key.as_str(), "enter" | "space")
                {
                    this.toggle_right_panel_files(cx);
                    cx.stop_propagation();
                }
            }))
    }

    pub(super) fn render_right_panel(
        &mut self,
        width: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let theme = Theme::current(cx);
        let active_terminal_id = self
            .active_right_panel_surface()
            .and_then(RightPanelSurface::terminal_id);
        if self.right_panel_pending_terminal_focus == active_terminal_id
            && let Some(terminal_id) = active_terminal_id
            && let Some(terminal) = self.right_panel_terminals.get(&terminal_id)
        {
            let focus_handle = terminal.read(cx).focus_handle(cx);
            window.focus(&focus_handle, cx);
            self.right_panel_pending_terminal_focus = None;
        }
        let body = match self.active_right_panel_surface().cloned() {
            None => div().into_any_element(),
            Some(RightPanelSurface::BackgroundWork { key, .. }) => self
                .render_background_work_surface(&key, cx)
                .into_any_element(),
            Some(RightPanelSurface::Files) => self
                .render_right_panel_files(
                    self.right_panel_files_selected_path.clone(),
                    width,
                    window,
                    cx,
                )
                .into_any_element(),
            Some(RightPanelSurface::Diff) => self
                .render_right_panel_diff(width, window, cx)
                .into_any_element(),
            Some(RightPanelSurface::Context) => self.render_context_surface(cx),
            Some(RightPanelSurface::Terminal(terminal_id)) => self
                .right_panel_terminals
                .get(&terminal_id)
                .cloned()
                .inspect(|terminal| {
                    terminal.update(cx, |terminal, _| terminal.set_panel_width(width));
                })
                .map(IntoElement::into_any_element)
                .unwrap_or_else(|| {
                    self.render_right_panel_empty_message(
                        tr!("right_panel.terminal_unavailable"),
                        tr!("right_panel.terminal_unavailable_description"),
                        cx,
                    )
                    .into_any_element()
                }),
            Some(RightPanelSurface::File(path)) => self
                .render_right_panel_files(Some(path), width, window, cx)
                .into_any_element(),
            Some(RightPanelSurface::AttachmentFile(attachment)) => self
                .render_right_panel_file(
                    attachment.editor_path(),
                    Some(attachment),
                    width,
                    window,
                    cx,
                )
                .into_any_element(),
            Some(RightPanelSurface::PastedText { id, name, text }) => self
                .render_right_panel_pasted_text(id, &name, &text, window, cx)
                .into_any_element(),
            Some(RightPanelSurface::SideChat { id, .. }) => {
                self.render_side_chat_surface(id, window, cx)
            }
            Some(RightPanelSurface::Browser(browser_id)) => {
                let browser = self.ensure_right_panel_browser(browser_id, window, cx);
                if self
                    .right_panel_pending_browser_focus
                    .take_if(|pending| *pending == browser_id)
                    .is_some()
                {
                    browser.update(cx, |view, cx| view.focus_default(window, cx));
                }
                browser.into_any_element()
            }
        };

        div()
            .id("right-panel")
            .w(px(width))
            .h_full()
            .flex_none()
            .flex()
            .flex_col()
            .min_w_0()
            .border_l_1()
            .border_color(theme.border_strong)
            .bg(theme.surface)
            .relative()
            .child(self.render_right_panel_header(window, cx))
            .child(body)
            .child(self.render_panel_resize_handle(
                "right-panel-resize-handle",
                PanelResizeTarget::RightPanel,
                cx,
            ))
    }

    fn ensure_browser_view_with(
        &mut self,
        browser_id: Uuid,
        embedded: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<crate::browser::BrowserView> {
        if let Some(browser) = self.right_panel_browsers.get(&browser_id) {
            return browser.clone();
        }
        let browser = cx.new(|cx| {
            if embedded {
                crate::browser::BrowserView::new_embedded(window, cx)
            } else {
                crate::browser::BrowserView::new(window, cx)
            }
        });
        // Tab titles and toolbar state live on the browser entity; the panel
        // chrome re-renders when they move.
        cx.observe(&browser, |_, _, cx| cx.notify()).detach();
        self.right_panel_browsers
            .insert(browser_id, browser.clone());
        browser
    }

    fn ensure_right_panel_browser(
        &mut self,
        browser_id: Uuid,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<crate::browser::BrowserView> {
        self.ensure_browser_view_with(browser_id, false, window, cx)
    }

    fn ensure_right_panel_embedded_browser(
        &mut self,
        browser_id: Uuid,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<crate::browser::BrowserView> {
        self.ensure_browser_view_with(browser_id, true, window, cx)
    }

    /// Drop browser views whose tab or file editor no longer exists in any session.
    pub(super) fn retain_right_panel_browsers(&mut self) {
        let retained_browser_ids = self
            .right_panel_surfaces
            .iter()
            .filter_map(RightPanelSurface::browser_id)
            .chain(
                self.right_panel_file_editors
                    .values()
                    .filter_map(|editor| editor.webview_id),
            )
            .chain(self.right_panel_session_states.values().flat_map(|state| {
                state
                    .surfaces
                    .iter()
                    .filter_map(RightPanelSurface::browser_id)
                    .chain(
                        state
                            .file_editors
                            .values()
                            .filter_map(|editor| editor.webview_id),
                    )
            }))
            .collect::<HashSet<_>>();
        self.right_panel_browsers
            .retain(|browser_id, _| retained_browser_ids.contains(browser_id));
    }

    fn active_file_webview_id(&self, display_path: &str, editor_path: &str) -> Option<Uuid> {
        let editor = self.right_panel_file_editors.get(editor_path)?;
        if editor.source_unavailable {
            return None;
        }
        file_webview_id_if_active(
            display_path,
            editor.preview,
            editor.reading,
            editor.webview_loaded_epoch,
            matches!(editor.pdf_path, Some(Ok(_))),
            editor.webview_id,
        )
    }

    /// The native WebView that belongs on screen right now, across Browser tabs,
    /// HTML artifact previews, and PDF previews.
    pub(super) fn active_right_panel_webview_id(&self) -> Option<Uuid> {
        active_webview_id_for_state(
            self.right_panel_visible,
            self.right_panel_slide.is_some(),
            self.active_right_panel_surface(),
            self.right_panel_files_selected_path.as_deref(),
            |display_path, editor_path| self.active_file_webview_id(display_path, editor_path),
        )
    }

    /// Whether any GPUI overlay that could float above the right panel is
    /// open. The native webview always draws over GPUI, so while this holds
    /// the live page swaps for a frozen snapshot.
    fn any_overlay_open(&self, cx: &App) -> bool {
        self.menus.borrow().values().any(ContextMenuHandle::is_open)
            || self.settings_page.is_some()
            || self.command_palette.is_open()
            || self.task_switcher.is_open()
            || self.commit_dialog.is_some()
            || self.goal_dialog.is_some()
            || self.routine_dialog.is_some()
            || self.image_preview.is_some()
            || self.composer.read(cx).context_menu_open(cx)
            || self
                .right_panel_browsers
                .values()
                .any(|browser| browser.read(cx).overlay_open(cx))
    }

    /// Once per frame, from the very top of the app's render: push down to
    /// every browser whether its native view belongs on screen. This is the
    /// single authority — tab switches, panel toggles, session switches, the
    /// settings page and overlay menus all funnel through here, so a webview
    /// can never linger over unrelated UI.
    pub(super) fn sync_browser_webviews(&mut self, cx: &mut Context<Self>) {
        if self.right_panel_browsers.is_empty() {
            return;
        }
        // With the scene overlay compositing GPUI's deferred draws above
        // native views, open menus never occlude the webview — the snapshot
        // swap is purely the fallback for a window where enabling it failed.
        let overlay_open = !self.scene_overlay_enabled && self.any_overlay_open(cx);
        // A webview composites above the GPUI scene, so the panel's clip does
        // not apply to it: shown mid-slide it would hang over the transcript
        // at full width. Keep it down until the panel has finished moving.
        let active_browser = self.active_right_panel_webview_id();
        for (browser_id, browser) in &self.right_panel_browsers {
            let surface_visible = active_browser == Some(*browser_id);
            browser.update(cx, |view, cx| {
                view.sync_native_state(surface_visible, overlay_open, cx);
            });
        }
    }

    fn ensure_right_panel_terminal(&mut self, terminal_id: Uuid, cx: &mut Context<Self>) {
        let Some(working_directory) = self
            .selected_workspace_path()
            .map(std::path::Path::to_path_buf)
        else {
            self.right_panel_terminals.remove(&terminal_id);
            return;
        };
        let matches_project = self
            .right_panel_terminals
            .get(&terminal_id)
            .is_some_and(|terminal| terminal.read(cx).working_directory() == working_directory);
        if !matches_project {
            self.right_panel_terminals.insert(
                terminal_id,
                cx.new(|cx| TerminalView::new(working_directory.clone(), cx)),
            );
        }
    }

    pub(super) fn ensure_right_panel_terminals(&mut self, cx: &mut Context<Self>) {
        let active_terminal_ids = self
            .right_panel_surfaces
            .iter()
            .filter_map(RightPanelSurface::terminal_id)
            .collect::<Vec<_>>();
        let retained_terminal_ids = active_terminal_ids
            .iter()
            .copied()
            .chain(self.right_panel_session_states.values().flat_map(|state| {
                state
                    .surfaces
                    .iter()
                    .filter_map(RightPanelSurface::terminal_id)
            }))
            .collect::<HashSet<_>>();
        self.right_panel_terminals
            .retain(|terminal_id, _| retained_terminal_ids.contains(terminal_id));
        for terminal_id in active_terminal_ids {
            self.ensure_right_panel_terminal(terminal_id, cx);
        }
    }

    fn render_right_panel_header(&self, window: &Window, cx: &mut Context<Self>) -> Stateful<Div> {
        let theme = Theme::current(cx);
        let active_surface = self.right_panel_active_surface;
        let mut tabs = div()
            .id("right-panel-tabs")
            .h_full()
            .min_w_0()
            .flex_1()
            .flex()
            .items_center()
            .gap(px(4.0))
            .overflow_x_scroll()
            .track_scroll(&self.right_panel_tabs_scroll_handle);
        for (index, surface) in self.right_panel_surfaces.iter().cloned().enumerate() {
            let active = active_surface == Some(index);
            let dirty = self.right_panel_surface_is_dirty(&surface);
            let label = SharedString::from(match &surface {
                // Browser tabs read like browser tabs: the page title once
                // known, the address until then.
                RightPanelSurface::Browser(browser_id) => self
                    .right_panel_browsers
                    .get(browser_id)
                    .and_then(|browser| browser.read(cx).tab_label())
                    .unwrap_or_else(|| surface.label()),
                // A side chat's title can arrive after its tab opened.
                RightPanelSurface::SideChat { id, .. } => {
                    self.side_chat_title(*id).unwrap_or_else(|| surface.label())
                }
                _ => {
                    right_panel_tab_label(&surface, self.right_panel_files_selected_path.as_deref())
                }
            });
            let icon_path = match &surface {
                RightPanelSurface::SideChat { id, .. } if self.is_subagent_session(*id) => {
                    "icons/bot.svg"
                }
                _ => {
                    right_panel_tab_icon(&surface, self.right_panel_files_selected_path.as_deref())
                }
            };
            let uses_file_icon = matches!(
                &surface,
                RightPanelSurface::File(_) | RightPanelSurface::AttachmentFile(_)
            ) || matches!(&surface, RightPanelSurface::Files)
                && self.right_panel_files_selected_path.is_some();
            let activate_weak = cx.entity().downgrade();
            let close_weak = cx.entity().downgrade();
            tabs = tabs.child(
                div()
                    .id(SharedString::from(format!("right-panel-tab-{index}")))
                    .h(px(28.0))
                    .min_w(px(100.0))
                    .max_w(px(176.0))
                    .px(px(8.0))
                    .rounded(px(6.0))
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .cursor_default()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .when(active, |element| element.bg(theme.overlay_strong))
                    .when(!active, |element| {
                        element.hover(|element| element.bg(theme.overlay))
                    })
                    .child(if uses_file_icon {
                        file_icon(icon_path, RIGHT_PANEL_FILE_ICON_SIZE).into_any_element()
                    } else {
                        let size = if matches!(surface, RightPanelSurface::Files) {
                            RIGHT_PANEL_FOLDER_ICON_SIZE
                        } else {
                            RIGHT_PANEL_ICON_SIZE
                        };
                        icon(icon_path, size, theme.text_secondary).into_any_element()
                    })
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .truncate()
                            .text_size(sp(SMALL_UI_FONT_SIZE))
                            .text_color(if active {
                                theme.text
                            } else {
                                theme.text_secondary
                            })
                            .child(label),
                    )
                    .when(dirty, |element| {
                        element.child(
                            div()
                                .id(SharedString::from(format!("right-panel-tab-dirty-{index}")))
                                .size(px(7.0))
                                .flex_none()
                                .rounded_full()
                                .bg(theme.warning)
                                .tooltip(|window, cx| {
                                    Tooltip::new(tr!(
                                        "files.unsaved_changes",
                                        shortcut =
                                            crate::platform::primary_shortcut("⌘S", "Ctrl+S")
                                    ))
                                    .build(window, cx)
                                }),
                        )
                    })
                    .child(
                        div()
                            .id(SharedString::from(format!("close-right-panel-tab-{index}")))
                            .size(px(16.0))
                            .flex_none()
                            .rounded(px(4.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .hover(|element| element.bg(theme.overlay_strong))
                            .child(icon("icons/x.svg", 10.0, theme.text_tertiary))
                            .on_click(move |_, _, cx| {
                                cx.stop_propagation();
                                let _ = close_weak.update(cx, |this, cx| {
                                    this.close_right_panel_surface(index, cx);
                                });
                            }),
                    )
                    .on_click(move |_, _, cx| {
                        let _ = activate_weak.update(cx, |this, cx| {
                            this.right_panel_active_surface = Some(index);
                            this.reveal_right_panel_tab(index);
                            this.request_active_terminal_focus();
                            cx.notify();
                        });
                    }),
            );
        }
        tabs = tabs.child(div().w(px(TAB_SCROLL_FADE_WIDTH)).h(px(1.0)).flex_none());

        let header = div()
            .id("right-panel-header")
            .h(px(48.0))
            .flex_none()
            .border_b_1()
            .border_color(theme.border)
            .flex()
            .items_center()
            .gap(px(RIGHT_TITLEBAR_GAP))
            .pl(px(10.0))
            .pr(px(
                self.right_titlebar_controls_width(window, cx) + RIGHT_TITLEBAR_GAP
            ))
            .child(
                div()
                    .relative()
                    .h_full()
                    .min_w_0()
                    .flex_1()
                    .overflow_hidden()
                    .child(tabs)
                    .when_some(self.right_panel_pending_tab_reveal, |element, tab_index| {
                        element.child(tab_scroll_reveal_guard(
                            self.right_panel_tabs_scroll_handle.clone(),
                            tab_index,
                            cx.entity().downgrade(),
                        ))
                    })
                    .child(tab_scroll_fade(
                        self.right_panel_tabs_scroll_handle.clone(),
                        TabScrollFadeSide::Left,
                        theme.surface,
                    ))
                    .child(tab_scroll_fade(
                        self.right_panel_tabs_scroll_handle.clone(),
                        TabScrollFadeSide::Right,
                        theme.surface,
                    )),
            );

        self.window_drag_region(header, cx)
    }

    fn render_right_panel_files(
        &mut self,
        selected_path: Option<String>,
        panel_width: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let tree_width = self
            .right_panel_file_tree_visible
            .then(|| fitted_file_tree_width(panel_width, self.right_panel_file_tree_width));
        let pane_width = panel_width - tree_width.unwrap_or_default();
        let tree = tree_width
            .map(|width| self.render_right_panel_file_tree(selected_path.as_deref(), width, cx));
        let editor = if let Some(path) = selected_path {
            self.render_right_panel_file(path, None, pane_width, window, cx)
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
            let empty_state: AnyElement =
                match self.selected_workspace_path().map(Path::to_path_buf) {
                    Some(folder) => {
                        let focus = self.transcript_control_focus("files-empty-reveal-folder", cx);
                        let key_folder = folder.clone();
                        empty_state
                            .id("files-empty-reveal-folder")
                            .track_focus(&focus)
                            .tab_index(0)
                            .cursor_pointer()
                            .hover(|style| style.bg(theme.overlay))
                            .focus_visible(|style| style.border_color(theme.accent))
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

    fn file_header(display_path: Option<String>, pane_width: f32, theme: Theme) -> Div {
        // Reserve space for four buttons, five gaps, padding and a short title.
        let compact = pane_width
            < 4.0 * RIGHT_PANEL_TOGGLE_SIZE + 5.0 * 8.0 + 32.0 + RIGHT_PANEL_ICON_SIZE + 32.0;
        div()
            .h(px(42.0))
            .flex_none()
            .px(px(if compact { 4.0 } else { 16.0 }))
            .flex()
            .items_center()
            .gap(px(if compact { 0.0 } else { 8.0 }))
            .border_b_1()
            .border_color(theme.border)
            .when(!compact, |header| match &display_path {
                Some(path) => header.child(file_icon(
                    file_icon_for_path(path),
                    RIGHT_PANEL_FILE_ICON_SIZE,
                )),
                None => header.child(icon(
                    "icons/folder.svg",
                    RIGHT_PANEL_FOLDER_ICON_SIZE,
                    theme.text_tertiary,
                )),
            })
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .truncate()
                    .text_size(sp(SMALL_UI_FONT_SIZE))
                    .text_color(theme.text_secondary)
                    .child(display_path.unwrap_or_else(|| "/".into())),
            )
    }

    fn file_header_button(id: impl Into<gpui::ElementId>, theme: Theme) -> Stateful<Div> {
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
            .focus_visible(|style| style.border_1().border_color(theme.accent))
    }

    fn render_file_tree_toggle(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let theme = Theme::current(cx);
        let focus = self.transcript_control_focus("file-tree-toggle", cx);
        let label = if self.right_panel_file_tree_visible {
            tr!("command_palette.hide_sidebar")
        } else {
            tr!("command_palette.show_sidebar")
        };
        Self::file_header_button("file-tree-toggle", theme)
            .track_focus(&focus)
            .tab_index(0)
            .when(self.right_panel_file_tree_visible, |button| {
                button.bg(theme.overlay_strong)
            })
            .child(icon("icons/list.svg", RIGHT_PANEL_ICON_SIZE, theme.text))
            .tooltip(Tooltip::text(label))
            .on_activation(cx, |this, _, cx| {
                this.right_panel_file_tree_visible = !this.right_panel_file_tree_visible;
                cx.notify();
            })
    }

    fn render_right_panel_file_tree(
        &self,
        selected_path: Option<&str>,
        width: f32,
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
            .child(self.render_right_panel_working_tree(selected_path, cx))
            .child(self.render_panel_resize_handle(
                "right-panel-file-tree-resize-handle",
                PanelResizeTarget::FileTree,
                cx,
            ))
    }

    fn render_right_panel_working_tree(
        &self,
        selected_path: Option<&str>,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = Theme::current(cx);
        if self.selected_project().is_none() {
            return self.render_right_panel_empty_message(
                tr!("files.no_project_open"),
                tr!("files.no_project_open_description"),
                cx,
            );
        }
        let entity = cx.entity().downgrade();
        let selected_path = selected_path.map(str::to_owned);
        let filter_focus = self.right_panel_files_filter.focus_handle(cx);
        let filtering = !self
            .right_panel_files_filter
            .read(cx)
            .content()
            .trim()
            .is_empty();
        let empty_message = filtering
            .then(|| match &self.right_panel_filtered_working_tree {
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
                        TextField::new(
                            "right-panel-files-filter",
                            self.right_panel_files_filter.clone(),
                        )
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
                    .child(
                        list(
                            self.right_panel_files_list_state.clone(),
                            move |index, _window, cx| {
                                entity
                                    .upgrade()
                                    .map(|entity| {
                                        entity.update(cx, |this, cx| {
                                            this.render_right_panel_working_tree_row(
                                                index,
                                                selected_path.as_deref(),
                                                cx,
                                            )
                                        })
                                    })
                                    .unwrap_or_else(|| div().into_any_element())
                            },
                        )
                        .size_full()
                        .py(px(6.0)),
                    )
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
                        &self.right_panel_files_list_state,
                        &self.right_panel_files_scrollbar,
                    )),
            )
    }

    fn render_right_panel_working_tree_row(
        &self,
        index: usize,
        selected_path: Option<&str>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let filtering = !self
            .right_panel_files_filter
            .read(cx)
            .content()
            .trim()
            .is_empty();
        let entries = if filtering {
            self.right_panel_filtered_working_tree
                .as_deref()
                .unwrap_or_default()
        } else {
            &self.right_panel_working_tree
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
                this.navigate_right_panel_file_tree(index, event, window, cx);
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
            let focus =
                self.transcript_control_focus(format!("right-panel-directory-{relative_path}"), cx);
            let keyboard_path = absolute_path.clone();
            row.track_focus(&focus)
                .tab_index(0)
                .focus_visible(|style| style.border_1().border_color(theme.accent))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.toggle_right_panel_directory(&absolute_path, cx);
                }))
                .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                    if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                        this.toggle_right_panel_directory(&keyboard_path, cx);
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
            let raku = cx.entity().downgrade();
            let row = row
                .track_focus(menu.trigger_focus_handle())
                .tab_index(0)
                .focus_visible(|style| style.border_1().border_color(theme.accent))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.open_right_panel_file(relative_path.clone(), cx);
                }))
                .on_key_down(cx.listener(move |this, event: &KeyDownEvent, window, cx| {
                    let key = event.keystroke.key.as_str();
                    if matches!(key, "enter" | "space") {
                        this.open_right_panel_file(keyboard_path.clone(), cx);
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

    fn navigate_right_panel_file_tree(
        &self,
        index: usize,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let filtering = !self
            .right_panel_files_filter
            .read(cx)
            .content()
            .trim()
            .is_empty();
        let entries = if filtering {
            self.right_panel_filtered_working_tree
                .as_deref()
                .unwrap_or_default()
        } else {
            &self.right_panel_working_tree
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
            self.transcript_control_focus(
                format!("right-panel-directory-{}", entry.relative_path),
                cx,
            )
        } else {
            let menu_id = SharedString::from(format!(
                "right-panel-file-menu-{}",
                entry.absolute_path.display()
            ));
            self.menu_handle(menu_id, cx).trigger_focus_handle().clone()
        };
        self.right_panel_files_list_state
            .scroll_to_reveal_item(target);
        window.defer(cx, move |window, cx| focus.focus(window, cx));
        cx.stop_propagation();
        cx.notify();
    }

    fn reset_right_panel_files_list(&self, count: usize) {
        let scroll = self.right_panel_files_list_state.logical_scroll_top();
        self.right_panel_files_list_state
            .reset_with_uniform_height(count, px(30.0));
        self.right_panel_files_list_state.scroll_to(scroll);
    }

    fn toggle_right_panel_directory(&mut self, path: &Path, cx: &mut Context<Self>) {
        if self
            .right_panel_files_filter
            .read(cx)
            .content()
            .trim()
            .is_empty()
        {
            if !self.right_panel_expanded_paths.remove(path) {
                self.right_panel_expanded_paths.insert(path.to_owned());
            }
            self.refresh_right_panel_working_tree(cx);
        } else {
            if !self.right_panel_files_filter_collapsed_paths.remove(path) {
                self.right_panel_files_filter_collapsed_paths
                    .insert(path.to_owned());
            }
            self.sync_right_panel_files_filter(cx);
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
    fn render_right_panel_pasted_text(
        &mut self,
        id: Uuid,
        name: &SharedString,
        text: &SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = Theme::current(cx);
        let plain = self.pasted_text_plain.contains(&id);
        let body = if plain {
            self.render_pasted_plain_text(id, text, window, cx)
        } else {
            self.render_file_markdown_preview(
                &pasted_text_preview_key(id),
                name,
                MarkdownPreviewSource::Text(text),
                cx,
            )
        };
        let (icon_path, label) = if plain {
            ("icons/eye.svg", tr!("files.render_markdown"))
        } else {
            ("icons/file.svg", tr!("files.view_plain_text"))
        };
        let focus = self.transcript_control_focus("pasted-text-view-toggle", cx);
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
        let text_size = self.state.code_font_size;
        let line_height = (text_size * 1.5).round();
        let scroll = self.pasted_text_scroll.clone();
        div()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .relative()
            .bg(theme.surface)
            .font_family(md::render::MONO_FAMILY)
            .text_size(px(text_size))
            .line_height(px(line_height))
            .child(
                div()
                    .id("pasted-text-view")
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&scroll)
                    .child(div().px(px(14.0)).py(px(10.0)).child(view)),
            )
            .child(scrollbar::vertical(&scroll, &self.pasted_text_scrollbar))
    }

    fn render_right_panel_file(
        &mut self,
        relative_path: String,
        attachment: Option<AttachmentFile>,
        pane_width: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = Theme::current(cx);
        let display_path = attachment
            .as_ref()
            .map(|attachment| attachment.name.to_string())
            .unwrap_or_else(|| relative_path.clone());
        let (editor_state, writable, _) =
            self.ensure_right_panel_file_editor(&relative_path, attachment.clone(), window, cx);

        let is_markdown = file_highlighter_language(&display_path) == "markdown";
        let is_image = attachment.is_none() && is_image_file(&display_path);
        let is_svg = is_image && is_svg_file(&display_path);
        let is_pdf = super::artifacts::is_pdf_file(&display_path);
        let is_html = super::artifacts::is_html_file(&display_path);
        let is_tabular = super::artifacts::is_tabular_file(&display_path);
        let preview = if is_pdf {
            true
        } else if is_image || is_html || is_tabular {
            self.right_panel_file_editors[&relative_path].preview
        } else {
            is_markdown && self.state.markdown_preview
        };
        let editor_snapshot = &self.right_panel_file_editors[&relative_path];
        let reading = editor_snapshot.reading;
        let initial_loading = reading
            && (attachment.is_some()
                || (is_image && editor_snapshot.image.is_none())
                || (is_pdf && editor_snapshot.pdf_path.is_none())
                || (is_tabular && preview && editor_snapshot.csv.is_none())
                || (is_html
                    && preview
                    && editor_snapshot.webview_loaded_epoch == 0
                    && editor_snapshot.local_path.is_none()
                    && editor_snapshot.disk_content.is_empty()));
        let show_reload_preview = !initial_loading
            && ((is_pdf && matches!(editor_snapshot.pdf_path, Some(Ok(_))))
                || (is_html && preview && !editor_snapshot.source_unavailable));
        let html_unavailable = editor_snapshot.source_unavailable;
        let webview_loading = editor_snapshot
            .webview_id
            .and_then(|id| self.right_panel_browsers.get(&id))
            .is_some_and(|browser| browser.read(cx).is_loading());
        let body = if initial_loading {
            self.render_right_panel_empty_message(
                tr!("files.loading_file"),
                tr!("files.preparing_editor"),
                cx,
            )
        } else if is_pdf {
            self.render_file_pdf_preview(&relative_path, window, cx)
        } else if is_html && preview && html_unavailable {
            let reason = self.right_panel_file_editors[&relative_path]
                .disk_content
                .clone();
            self.render_right_panel_empty_message(tr!("files.preview_unavailable"), reason, cx)
        } else if is_html && preview {
            self.render_file_html_preview(&relative_path, attachment.as_ref(), window, cx)
        } else if is_tabular && preview {
            self.render_file_csv_preview(&relative_path, &display_path, window, cx)
        } else if is_image && preview {
            self.render_file_image_preview(&relative_path, cx)
        } else if preview {
            self.render_file_markdown_preview(
                &relative_path,
                &display_path,
                MarkdownPreviewSource::Editor(&editor_state),
                cx,
            )
        } else {
            self.render_file_editor_body(
                &relative_path,
                &editor_state,
                pane_width,
                writable,
                window,
                cx,
            )
        };
        let reload_preview_button = show_reload_preview.then(|| {
            let focus = self.transcript_control_focus("file-preview-reload", cx);
            let reload_icon: AnyElement = if webview_loading {
                motion::spin(icon(
                    "icons/loader-circle.svg",
                    RIGHT_PANEL_ICON_SIZE,
                    theme.text,
                ))
            } else {
                icon("icons/rotate-cw.svg", RIGHT_PANEL_ICON_SIZE, theme.text).into_any_element()
            };
            let click_path = relative_path.clone();
            let key_path = relative_path.clone();
            Self::file_header_button("file-preview-reload", theme)
                .track_focus(&focus)
                .tab_index(0)
                .child(reload_icon)
                .tooltip(Tooltip::text(tr!("files.reload_preview")))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.reload_right_panel_file_preview(&click_path, cx);
                }))
                .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                    if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                        this.reload_right_panel_file_preview(&key_path, cx);
                        cx.stop_propagation();
                    }
                }))
        });
        let preview_toggle = (is_markdown || is_svg || is_html || is_tabular).then(|| {
            let focus = self.transcript_control_focus("file-preview-toggle", cx);
            let (icon_path, label) = if is_svg {
                if preview {
                    ("icons/file.svg", tr!("files.view_svg_source"))
                } else {
                    ("icons/eye.svg", tr!("files.preview_svg"))
                }
            } else if is_html {
                if preview {
                    if attachment.is_some() {
                        ("icons/file.svg", tr!("files.view_html_source"))
                    } else {
                        ("icons/pencil.svg", tr!("files.edit_html_source"))
                    }
                } else {
                    ("icons/eye.svg", tr!("files.preview_html"))
                }
            } else if is_tabular {
                if preview {
                    if attachment.is_some() {
                        ("icons/file.svg", tr!("files.view_table_source"))
                    } else {
                        ("icons/pencil.svg", tr!("files.edit_table_source"))
                    }
                } else {
                    ("icons/ant/table.svg", tr!("files.preview_table"))
                }
            } else if preview {
                if attachment.is_some() {
                    ("icons/file.svg", tr!("files.view_markdown_source"))
                } else {
                    ("icons/pencil.svg", tr!("files.edit_markdown_source"))
                }
            } else {
                ("icons/eye.svg", tr!("files.preview_markdown"))
            };
            let click_path = relative_path.clone();
            let key_path = relative_path.clone();
            Self::file_header_button("file-preview-toggle", theme)
                .track_focus(&focus)
                .tab_index(0)
                .child(icon(icon_path, RIGHT_PANEL_ICON_SIZE, theme.text))
                .tooltip(move |window, cx| Tooltip::new(label.clone()).build(window, cx))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.toggle_file_preview(&click_path, cx);
                }))
                .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                    if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                        this.toggle_file_preview(&key_path, cx);
                        cx.stop_propagation();
                    }
                }))
        });
        let attach_rel_path = attachment.is_none().then(|| relative_path.clone());
        let attach_weak = cx.entity().downgrade();
        let file_actions = attachment
            .as_ref()
            .map(|attachment| attachment.path.clone())
            .or_else(|| {
                self.selected_workspace_path()
                    .map(|workspace| workspace.join(&relative_path))
            })
            .map(|path| {
                let menu_id =
                    SharedString::from(format!("right-panel-file-actions-{}", path.display()));
                let menu = self.menu_handle(menu_id.clone(), cx);
                dropdown_menu(
                    Self::file_header_button(menu_id.clone(), theme)
                        .child(icon(
                            "icons/ellipsis.svg",
                            RIGHT_PANEL_ICON_SIZE,
                            theme.text,
                        ))
                        .tooltip(Tooltip::text(tr!("files.actions"))),
                    menu_id,
                    &menu,
                    MenuAlign::BelowRight,
                    move |_| {
                        let mut items = Vec::new();
                        if let Some(rel) = attach_rel_path.clone() {
                            let raku = attach_weak.clone();
                            items.push(MenuItem::new(
                                tr!("files.attach_as_context"),
                                move |window, cx| {
                                    let _ = raku.update(cx, |raku, cx| {
                                        raku.attach_file_as_context(&rel, window, cx);
                                    });
                                },
                            ));
                            items.push(MenuItem::Separator);
                        }
                        items.extend(file_menu_items(path.clone()));
                        items
                    },
                )
            });

        let header = Self::file_header(Some(display_path), pane_width, theme)
            .children(reload_preview_button)
            .children(preview_toggle)
            .children(file_actions)
            .when(attachment.is_none(), |header| {
                header.child(self.render_file_tree_toggle(cx))
            });

        div()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .flex()
            .flex_col()
            .child(header)
            .child(body)
    }

    fn ensure_right_panel_file_editor(
        &mut self,
        relative_path: &str,
        attachment: Option<AttachmentFile>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (Entity<TextInput>, bool, bool) {
        if let Some(editor) = self.right_panel_file_editors.get(relative_path) {
            return (editor.state.clone(), editor.writable, editor.dirty);
        }

        // Reached from `render`, so the file cannot be read here. The editor
        // starts empty and locked, and `read_right_panel_file_into_editor`
        // fills it in from the background executor a frame or two later.
        let language = file_highlighter_language(relative_path);
        let display_path = attachment
            .as_ref()
            .map(|attachment| attachment.name.to_string())
            .unwrap_or_else(|| relative_path.to_owned());
        let raku = cx.entity().downgrade();
        let state = cx.new(|cx| {
            let mut input = TextInput::new(window, cx)
                .multi_line()
                .syntax(Some(language))
                .read_only(true);
            // Source mode offers the same chat actions as the rendered
            // preview's menu, after the field's own editing entries.
            input.set_context_menu_extras(Rc::new(move |selected, cx| {
                let can_side_chat = raku
                    .upgrade()
                    .is_some_and(|raku| raku.read(cx).side_chat_parent_session().is_some());
                file_excerpt_chat_menu_items(
                    display_path.clone(),
                    selected,
                    can_side_chat,
                    Rc::new(|| {}),
                    raku.clone(),
                )
            }));
            input
        });

        self.right_panel_file_editors.insert(
            relative_path.to_owned(),
            RightPanelFileEditor {
                state: state.clone(),
                attachment,
                disk_content: String::new(),
                local_path: None,
                image: None,
                pdf_path: None,
                pdf_fingerprint: None,
                csv: None,
                csv_view: None,
                webview_id: None,
                webview_loaded_epoch: 0,
                preview: true,
                preview_epoch: 0,
                parse_epoch: 0,
                writable: false,
                dirty: false,
                reading: false,
                read_epoch: 0,
                source_unavailable: false,
            },
        );

        // Dirty tracking follows content edits. Observing raw notifies would
        // also fire for caret blinks and selection drags, cloning the whole
        // file's text for each one.
        let subscribed_path = relative_path.to_owned();
        cx.subscribe(
            &state,
            move |this: &mut Self, state, event: &InputEvent, cx| {
                if !matches!(event, InputEvent::Edited) {
                    return;
                }
                let value = state.read(cx).content().to_owned();
                if let Some(editor) = this
                    .right_panel_file_editors
                    .get_mut(subscribed_path.as_str())
                {
                    let dirty = editor.writable && value != editor.disk_content;
                    if editor.dirty != dirty {
                        editor.dirty = dirty;
                        cx.notify();
                    }
                }
                // Any content change — typing, a replace, a reload from disk —
                // moves the text out from under an open find's match list.
                this.refresh_file_search_for_edit(subscribed_path.as_str(), cx);
            },
        )
        .detach();

        let focused_path = relative_path.to_owned();
        cx.subscribe(&state, move |this: &mut Self, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Focus) {
                this.reload_right_panel_file_if_clean(focused_path.as_str(), cx);
            }
        })
        .detach();

        self.read_right_panel_file_into_editor(relative_path.to_owned(), cx);
        (state, false, false)
    }

    /// Reads a file into its editor off the UI thread.
    ///
    /// One `read_to_string` of an arbitrarily large file — hundreds of frames
    /// for a big one — so it never runs in a frame. The editor keeps whatever
    /// it is already showing until the read lands.
    ///
    /// The result is applied only if the same session is still selected and the
    /// editor is still the one that asked, so a read started before a project
    /// or session switch cannot write another workspace's text into the view.
    fn read_right_panel_file_into_editor(&mut self, relative_path: String, cx: &mut Context<Self>) {
        let attachment = self
            .right_panel_file_editors
            .get(&relative_path)
            .and_then(|editor| editor.attachment.clone());
        let project_path = self
            .selected_workspace_path()
            .map(std::path::Path::to_path_buf);
        let session_id = self.state.selected_session;
        if attachment.is_none() && (project_path.is_none() || session_id.is_none()) {
            // Nothing to read from. Say so in the editor rather than leaving it
            // looking like an empty file.
            if let Some(editor) = self.right_panel_file_editors.get_mut(&relative_path) {
                editor.reading = false;
                editor.disk_content = tr!("files.no_project_is_open");
                editor.writable = false;
                // Previews with nothing to show report the reason on the same
                // "preview unavailable" card PDFs use, rather than sitting on
                // a loading placeholder or an empty native WebView. The
                // preview toggle is left as the user set it.
                editor.source_unavailable = true;
                if super::artifacts::is_tabular_file(&relative_path) {
                    editor.csv = Some(Err(editor.disk_content.clone()));
                }
                let state = editor.state.clone();
                let content = editor.disk_content.clone();
                state.update(cx, |state, cx| state.set_content(content, cx));
            }
            return;
        }
        let Some(editor) = self.right_panel_file_editors.get_mut(&relative_path) else {
            return;
        };
        // A second asker would only duplicate the read and race to apply it.
        if editor.reading {
            return;
        }
        editor.reading = true;
        editor.read_epoch += 1;
        let epoch = editor.read_epoch;
        let state_id = editor.state.entity_id();
        let client = self.daemon.client();
        let workspace = raku_client::WorkspaceClient::new(client.clone());
        let reading_attachment = attachment.is_some();

        cx.spawn(async move |raku, cx| {
            let (read, deleted) = cx
                .background_executor()
                .spawn({
                    let project_path = project_path.clone();
                    let relative_path = relative_path.clone();
                    async move {
                        if let Some(attachment) = attachment {
                            let read = read_attachment_file(&attachment, |command| {
                                client.request(Uuid::nil(), Uuid::nil(), command)
                            });
                            (read, false)
                        } else {
                            let project_path =
                                project_path.as_deref().expect("workspace checked above");
                            let read =
                                read_right_panel_file(&workspace, project_path, &relative_path);
                            let deleted = workspace_file_was_deleted(project_path, &relative_path);
                            (read, deleted)
                        }
                    }
                })
                .await;
            raku.update(cx, |raku, cx| {
                if raku.state.selected_session != session_id
                    || !reading_attachment
                        && raku.selected_workspace_path() != project_path.as_deref()
                {
                    // Restoring a session clears its in-flight flags before
                    // reading afresh. A stale result must not touch the editor
                    // for the same path in the newly selected session.
                    return;
                }
                let LoadedRightPanelFile {
                    content,
                    writable,
                    local_path,
                    image,
                    pdf_path,
                    pdf_fingerprint,
                    csv,
                } = read;
                let Some(editor) = raku.right_panel_file_editors.get_mut(&relative_path) else {
                    return;
                };
                // A save landed while the read was in flight, so this text
                // describes the file as it was before that save.
                if editor.read_epoch != epoch || editor.state.entity_id() != state_id {
                    return;
                }
                editor.reading = false;
                editor.source_unavailable = false;
                // An edit landed while the read was in flight; the user's text
                // wins over the copy on disk.
                if editor.dirty {
                    return;
                }
                if deleted {
                    raku.close_deleted_right_panel_file(&relative_path, cx);
                    return;
                }
                // Daemon-fetched PDFs carry no fingerprint, but their cache path
                // is content-hashed, so an unchanged path means unchanged bytes.
                let pdf_changed = pdf_path.is_some()
                    && (editor.pdf_path.is_none()
                        || editor.pdf_fingerprint != pdf_fingerprint
                        || matches!(
                            (&editor.pdf_path, &pdf_path),
                            (Some(Ok(prev)), Some(Ok(next))) if prev != next
                        )
                        || matches!(pdf_path, Some(Err(_))));
                let csv_changed =
                    csv.is_some() && (editor.disk_content != content || editor.csv.is_none());
                if editor.disk_content == content
                    && editor.writable == writable
                    && editor.local_path == local_path
                    && image.is_none()
                    && !pdf_changed
                    && !csv_changed
                {
                    // An empty read-only attachment still retires its loading
                    // placeholder even though its initial text did not change.
                    cx.notify();
                    return;
                }
                if editor.disk_content != content || editor.local_path != local_path || pdf_changed
                {
                    editor.preview_epoch = editor.preview_epoch.wrapping_add(1);
                }
                if image.is_some() || csv.is_some() {
                    // Fresher than any buffer parse still in flight.
                    editor.parse_epoch = editor.parse_epoch.wrapping_add(1);
                }
                editor.disk_content = content.clone();
                editor.local_path = local_path;
                editor.image = image;
                if pdf_path.is_some() {
                    editor.pdf_path = pdf_path;
                    editor.pdf_fingerprint = pdf_fingerprint;
                }
                let csv_replaced = csv.is_some();
                if let Some(csv_result) = csv {
                    editor.csv = Some(csv_result);
                }
                editor.writable = writable;
                editor.dirty = false;
                let state = editor.state.clone();
                state.update(cx, |state, cx| {
                    state.set_read_only(!writable);
                    state.set_content(content, cx);
                });
                if csv_replaced {
                    raku.refresh_csv_visible_rows(&relative_path, cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn render_file_image_preview(&self, relative_path: &str, cx: &mut Context<Self>) -> Div {
        let theme = Theme::current(cx);
        let editor = &self.right_panel_file_editors[relative_path];
        match editor.image.as_ref() {
            Some(Ok(source)) => {
                let unavailable = tr!("attachments.preview_unavailable");
                div()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .overflow_hidden()
                    .bg(theme.surface)
                    .p(px(20.0))
                    .child(
                        img(source.clone())
                            .size_full()
                            .object_fit(ObjectFit::Contain)
                            .with_fallback(move || {
                                div()
                                    .size_full()
                                    .flex()
                                    .flex_col()
                                    .items_center()
                                    .justify_center()
                                    .gap(px(8.0))
                                    .text_size(sp(SMALL_UI_FONT_SIZE))
                                    .text_color(theme.text_secondary)
                                    .child(icon("icons/alert.svg", 20.0, theme.text_tertiary))
                                    .child(unavailable.clone())
                                    .into_any_element()
                            }),
                    )
            }
            Some(Err(error)) => self.render_right_panel_empty_message(
                tr!("attachments.preview_unavailable"),
                error.clone(),
                cx,
            ),
            None => self.render_right_panel_empty_message(
                if editor.writable || editor.reading {
                    tr!("files.loading_file")
                } else {
                    tr!("attachments.preview_unavailable")
                },
                editor.disk_content.clone(),
                cx,
            ),
        }
    }

    /// The editor body: a line-number gutter beside soft-wrapped text.
    ///
    /// The gutter is *painted*, not laid out — one canvas that shapes only the
    /// numbers currently on screen, the way Zed's editor element does. A div per
    /// line would put one layout node per line of the file in every frame, which
    /// is what made large files crawl.
    ///
    /// Row heights come from the text's measured layout rather than a nominal
    /// line height, so a soft-wrapped line still gets exactly one number and the
    /// two columns cannot drift apart down a long file.
    fn render_file_editor_body(
        &mut self,
        relative_path: &str,
        editor_state: &Entity<TextInput>,
        pane_width: f32,
        writable: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        const GUTTER_PAD_RIGHT: f32 = 8.0;
        const CONTENT_PAD_TOP: f32 = 6.0;

        let text_size = self.state.code_font_size;
        let line_height = (text_size * 1.5).round();

        // An open find bar follows whichever file this body is showing; a
        // cheap comparison every frame, one recompute on the frame after the
        // visible file actually changes.
        self.sync_file_search_target(relative_path, cx);
        let find_bar = self.render_file_search_bar(pane_width, writable, window, cx);

        let theme = Theme::current(cx);
        let field = editor_state.read(cx);
        let line_count = field.content().split('\n').count().max(1);
        let heights = field.wrapped_line_heights();
        // A mono digit advances ~0.6em, so the gutter tracks the font size.
        let digit_width = (text_size * 0.6).ceil();
        let gutter_width = 20.0 + digit_width * (line_count.to_string().len() as f32);
        let content_height = if heights.is_empty() {
            px(line_height) * line_count as f32
        } else {
            heights.iter().fold(Pixels::ZERO, |total, h| total + *h)
        };

        let viewport = self.right_panel_editor_scroll_handle.clone();
        let number_color = theme.text_ghost;
        let gutter = canvas(
            |_, _, _| (),
            move |bounds: gpui::Bounds<Pixels>, _, window: &mut Window, cx: &mut App| {
                let visible = viewport.bounds();
                let mut y = bounds.origin.y;
                for number in 1..=line_count {
                    let height = heights
                        .get(number - 1)
                        .copied()
                        .unwrap_or_else(|| px(line_height));
                    // Everything below the viewport is unreachable from here on.
                    if y > visible.bottom() {
                        break;
                    }
                    if y + height >= visible.top() {
                        let text = SharedString::from(number.to_string());
                        let run = gpui::TextRun {
                            len: text.len(),
                            font: default_font(md::render::MONO_FAMILY),
                            color: number_color,
                            ..Default::default()
                        };
                        let line =
                            window
                                .text_system()
                                .shape_line(text, px(text_size), &[run], None);
                        let origin = point(bounds.right() - line.width, y);
                        let _ = line.paint(
                            origin,
                            px(line_height),
                            gpui::TextAlign::Left,
                            None,
                            window,
                            cx,
                        );
                    }
                    y += height;
                }
            },
        )
        .flex_none()
        .w(px(gutter_width - GUTTER_PAD_RIGHT))
        .h(content_height);

        // The find bar sits in normal flow above the scroll region — Zed's
        // buffer-search arrangement — so an open bar pushes the content and
        // its line-number gutter down instead of covering the first lines.
        div()
            .key_context("FileEditorPane")
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(theme.surface)
            .font_family(md::render::MONO_FAMILY)
            .text_size(px(text_size))
            .line_height(px(line_height))
            .children(find_bar)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .relative()
                    .child(
                        div()
                            .id(SharedString::from(format!("file-editor-{relative_path}")))
                            .size_full()
                            .overflow_y_scroll()
                            .track_scroll(&self.right_panel_editor_scroll_handle)
                            .child(
                                div()
                                    .w_full()
                                    .pt(px(CONTENT_PAD_TOP))
                                    .pb(px(CONTENT_PAD_TOP))
                                    .flex()
                                    .items_start()
                                    .child(gutter)
                                    .child(div().w(px(GUTTER_PAD_RIGHT)).flex_none())
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .pr(px(10.0))
                                            .child(editor_state.clone()),
                                    ),
                            ),
                    )
                    .child(scrollbar::vertical(
                        &self.right_panel_editor_scroll_handle,
                        &self.right_panel_editor_scrollbar,
                    )),
            )
    }

    pub(super) fn toggle_file_preview(&mut self, relative_path: &str, cx: &mut Context<Self>) {
        if is_svg_file(relative_path) {
            let Some(editor) = self.right_panel_file_editors.get_mut(relative_path) else {
                return;
            };
            editor.preview = !editor.preview;
            if editor.preview && !editor.reading && editor.writable {
                // Preview the current buffer, including unsaved source edits. Do
                // not hash or decode a potentially large SVG in the event handler.
                let content = editor.state.read(cx).content().to_owned();
                let state_id = editor.state.entity_id();
                editor.parse_epoch = editor.parse_epoch.wrapping_add(1);
                let epoch = editor.parse_epoch;
                let session_id = self.state.selected_session;
                let relative_path = relative_path.to_owned();
                cx.spawn(async move |raku, cx| {
                    let image = cx
                        .background_executor()
                        .spawn(async move {
                            file_image_source(content.into_bytes(), "preview.svg")
                                .map_err(|error| error.to_string())
                        })
                        .await;
                    let _ = raku.update(cx, |raku, cx| {
                        if raku.state.selected_session != session_id {
                            return;
                        }
                        let Some(editor) = raku.right_panel_file_editors.get_mut(&relative_path)
                        else {
                            return;
                        };
                        if editor.state.entity_id() != state_id || editor.parse_epoch != epoch {
                            return;
                        }
                        editor.image = Some(image);
                        cx.notify();
                    });
                })
                .detach();
            }
            cx.notify();
            return;
        }

        let display_name = self
            .right_panel_file_editors
            .get(relative_path)
            .and_then(|editor| editor.attachment.as_ref())
            .map(|attachment| attachment.name.to_string());
        let kind_path = display_name.as_deref().unwrap_or(relative_path);

        if super::artifacts::is_html_file(kind_path) {
            let Some(editor) = self.right_panel_file_editors.get_mut(relative_path) else {
                return;
            };
            editor.preview = !editor.preview;
            if editor.preview {
                editor.preview_epoch = editor.preview_epoch.wrapping_add(1);
            }
            cx.notify();
            return;
        }

        if super::artifacts::is_tabular_file(kind_path) {
            let delimiter = super::artifacts::tabular_delimiter(kind_path);
            let Some(editor) = self.right_panel_file_editors.get_mut(relative_path) else {
                return;
            };
            editor.preview = !editor.preview;
            if editor.preview && !editor.reading && editor.writable {
                let content = editor.state.read(cx).content().to_owned();
                let state_id = editor.state.entity_id();
                editor.parse_epoch = editor.parse_epoch.wrapping_add(1);
                let epoch = editor.parse_epoch;
                let session_id = self.state.selected_session;
                let relative_path = relative_path.to_owned();
                cx.spawn(async move |raku, cx| {
                    let table =
                        cx.background_executor()
                            .spawn(async move {
                                Arc::new(super::artifacts::parse_csv(&content, delimiter))
                            })
                            .await;
                    let _ = raku.update(cx, |raku, cx| {
                        if raku.state.selected_session != session_id {
                            return;
                        }
                        let Some(editor) = raku.right_panel_file_editors.get_mut(&relative_path)
                        else {
                            return;
                        };
                        if editor.state.entity_id() != state_id || editor.parse_epoch != epoch {
                            return;
                        }
                        editor.csv = Some(Ok(table));
                        raku.refresh_csv_visible_rows(&relative_path, cx);
                        cx.notify();
                    });
                })
                .detach();
            }
            cx.notify();
            return;
        }

        self.toggle_markdown_preview(cx);
    }

    fn reload_right_panel_file_preview(&mut self, relative_path: &str, cx: &mut Context<Self>) {
        let should_reload_disk = {
            let Some(editor) = self.right_panel_file_editors.get_mut(relative_path) else {
                return;
            };
            editor.preview_epoch = editor.preview_epoch.wrapping_add(1);
            editor.attachment.is_none() && !editor.dirty
        };
        if should_reload_disk {
            self.read_right_panel_file_into_editor(relative_path.to_owned(), cx);
        }
        cx.notify();
    }

    fn ensure_file_webview(
        &mut self,
        relative_path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<(Entity<crate::browser::BrowserView>, u64, u64)> {
        let webview_id = {
            let editor = self.right_panel_file_editors.get_mut(relative_path)?;
            *editor.webview_id.get_or_insert_with(Uuid::new_v4)
        };
        let browser = self.ensure_right_panel_embedded_browser(webview_id, window, cx);
        let editor = self.right_panel_file_editors.get(relative_path)?;
        Some((browser, editor.preview_epoch, editor.webview_loaded_epoch))
    }

    fn render_file_pdf_preview(
        &mut self,
        relative_path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let (pdf_path, reading, disk_content) = {
            let editor = &self.right_panel_file_editors[relative_path];
            (
                editor.pdf_path.clone(),
                editor.reading,
                editor.disk_content.clone(),
            )
        };
        match pdf_path {
            Some(Ok(path)) => {
                let Some((browser, preview_epoch, loaded_epoch)) =
                    self.ensure_file_webview(relative_path, window, cx)
                else {
                    return div().flex_1().min_h_0().min_w_0();
                };
                if loaded_epoch != preview_epoch {
                    if let Some(editor) = self.right_panel_file_editors.get_mut(relative_path) {
                        editor.webview_loaded_epoch = preview_epoch;
                    }
                    let read_dir = path.parent().unwrap_or(path.as_path()).to_path_buf();
                    browser.update(cx, |view, cx| view.load_local_file(&path, &read_dir, cx));
                }
                div().flex_1().min_h_0().min_w_0().child(browser)
            }
            Some(Err(error)) => {
                self.render_right_panel_empty_message(tr!("files.preview_unavailable"), error, cx)
            }
            None => self.render_right_panel_empty_message(
                if reading {
                    tr!("files.loading_file")
                } else {
                    tr!("files.preview_unavailable")
                },
                disk_content,
                cx,
            ),
        }
    }

    fn render_file_html_preview(
        &mut self,
        relative_path: &str,
        attachment: Option<&AttachmentFile>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let Some((browser, preview_epoch, loaded_epoch)) =
            self.ensure_file_webview(relative_path, window, cx)
        else {
            return div().flex_1().min_h_0().min_w_0();
        };
        if loaded_epoch != preview_epoch {
            let (dirty, local_path, html) = {
                let editor = &self.right_panel_file_editors[relative_path];
                (
                    editor.dirty,
                    editor.local_path.clone(),
                    editor.state.read(cx).content().to_owned(),
                )
            };
            if let Some(editor) = self.right_panel_file_editors.get_mut(relative_path) {
                editor.webview_loaded_epoch = preview_epoch;
            }
            let workspace = self
                .selected_workspace_path()
                .map(std::path::Path::to_path_buf);
            if !dirty
                && attachment.is_none()
                && let (Some(local_path), Some(workspace)) = (local_path, workspace.as_ref())
            {
                browser.update(cx, |view, cx| {
                    view.load_local_file(&local_path, workspace, cx);
                });
            } else {
                let base_dir = if attachment.is_none() {
                    workspace.and_then(|root| {
                        root.join(relative_path)
                            .parent()
                            .map(std::path::Path::to_path_buf)
                    })
                } else {
                    None
                };
                browser.update(cx, |view, cx| {
                    view.load_html_string(html, base_dir.as_deref(), cx);
                });
            }
        }
        div().flex_1().min_h_0().min_w_0().child(browser)
    }

    fn ensure_csv_view_state(
        &mut self,
        relative_path: &str,
        table: &super::artifacts::CsvTable,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .right_panel_file_editors
            .get(relative_path)
            .is_some_and(|editor| editor.csv_view.is_some())
        {
            return;
        }
        let filter = cx.new(|cx| TextInput::new(window, cx).placeholder(tr!("files.filter_rows")));
        let edited_path = relative_path.to_owned();
        cx.subscribe(
            &filter,
            move |this: &mut Self, _, event: &InputEvent, cx| {
                if !matches!(event, InputEvent::Edited) {
                    return;
                }
                this.refresh_csv_visible_rows(&edited_path, cx);
            },
        )
        .detach();

        let grid_focus = cx.focus_handle();
        let row_count = table.rows.len();
        let list_state = ListState::new(row_count, gpui::ListAlignment::Top, px(32.0));
        list_state.reset_with_uniform_height(row_count, px(32.0));
        let view = super::artifacts::CsvTableViewState {
            filter,
            sort: None,
            visible_rows: (0..row_count).collect(),
            list_state,
            v_scrollbar: ScrollbarState::new(),
            h_scroll_handle: ScrollHandle::new(),
            context_cell: Rc::new(std::cell::Cell::new(None)),
            rows_generation: 0,
            cursor: None,
            grid_focus: grid_focus.clone(),
        };
        // The cursor ring and the full-cell footer follow grid focus, and a
        // focus change alone does not re-render the cached right-panel pane.
        cx.on_focus(&grid_focus, window, |_, _, cx| cx.notify())
            .detach();
        cx.on_blur(&grid_focus, window, |_, _, cx| cx.notify())
            .detach();
        if let Some(editor) = self.right_panel_file_editors.get_mut(relative_path) {
            editor.csv_view = Some(view);
        }
    }

    fn toggle_csv_sort(&mut self, relative_path: &str, column: usize, cx: &mut Context<Self>) {
        let Some(editor) = self.right_panel_file_editors.get_mut(relative_path) else {
            return;
        };
        let Some(view) = editor.csv_view.as_mut() else {
            return;
        };
        view.sort = match view.sort {
            Some((col, super::artifacts::CsvSortDirection::Asc)) if col == column => {
                Some((column, super::artifacts::CsvSortDirection::Desc))
            }
            Some((col, super::artifacts::CsvSortDirection::Desc)) if col == column => None,
            _ => Some((column, super::artifacts::CsvSortDirection::Asc)),
        };
        self.refresh_csv_visible_rows(relative_path, cx);
        cx.notify();
    }

    /// Recomputes the CSV preview's filtered and sorted row order on a worker.
    /// Until it lands the previous order stays on screen (clamped to the
    /// current table), and a pass superseded by a newer keystroke, sort, or
    /// table is dropped by its generation.
    fn refresh_csv_visible_rows(&mut self, relative_path: &str, cx: &mut Context<Self>) {
        let session_id = self.state.selected_session;
        let Some(editor) = self.right_panel_file_editors.get_mut(relative_path) else {
            return;
        };
        let Some(Ok(table)) = editor.csv.clone() else {
            return;
        };
        let state_id = editor.state.entity_id();
        let Some(view) = editor.csv_view.as_mut() else {
            return;
        };
        let row_count = table.rows.len();
        if view.visible_rows.iter().any(|&index| index >= row_count) {
            view.visible_rows.retain(|&index| index < row_count);
            view.list_state
                .reset_with_uniform_height(view.visible_rows.len(), px(32.0));
        }
        view.sort = view.sort.filter(|(col, _)| *col < table.headers.len());
        view.rows_generation = view.rows_generation.wrapping_add(1);
        let generation = view.rows_generation;
        let query = view.filter.read(cx).content().to_owned();
        let sort = view.sort;
        let relative_path = relative_path.to_owned();
        cx.spawn(async move |raku, cx| {
            let rows = cx
                .background_executor()
                .spawn({
                    let table = Arc::clone(&table);
                    async move { super::artifacts::compute_visible_rows(&table, &query, sort) }
                })
                .await;
            let _ = raku.update(cx, |raku, cx| {
                if raku.state.selected_session != session_id {
                    return;
                }
                let Some(editor) = raku.right_panel_file_editors.get_mut(&relative_path) else {
                    return;
                };
                if editor.state.entity_id() != state_id
                    || !matches!(&editor.csv, Some(Ok(current)) if Arc::ptr_eq(current, &table))
                {
                    return;
                }
                let Some(view) = editor.csv_view.as_mut() else {
                    return;
                };
                if view.rows_generation != generation {
                    return;
                }
                view.visible_rows = rows;
                view.cursor = view.cursor.and_then(|(row, col)| {
                    let last = view.visible_rows.len().checked_sub(1)?;
                    Some((row.min(last), col))
                });
                view.list_state
                    .reset_with_uniform_height(view.visible_rows.len(), px(32.0));
                cx.notify();
            });
        })
        .detach();
    }

    fn render_file_csv_preview(
        &mut self,
        relative_path: &str,
        display_path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let csv = self.right_panel_file_editors[relative_path].csv.clone();
        let table = match csv {
            Some(Ok(table)) => table,
            Some(Err(error)) => {
                return self.render_right_panel_empty_message(
                    tr!("files.preview_unavailable"),
                    error,
                    cx,
                );
            }
            None => {
                return self.render_right_panel_empty_message(
                    tr!("files.loading_file"),
                    tr!("files.preparing_editor"),
                    cx,
                );
            }
        };

        self.ensure_csv_view_state(relative_path, &table, window, cx);
        let theme = Theme::current(cx);
        let (
            filter_entity,
            sort,
            visible_count,
            list_state,
            v_scrollbar,
            h_scroll,
            context_cell,
            grid_focus,
            cursor_raw_row,
        ) = {
            let view = self.right_panel_file_editors[relative_path]
                .csv_view
                .as_ref()
                .expect("csv_view ensured above");
            let cursor = view.cursor.unwrap_or((0, 0));
            (
                view.filter.clone(),
                view.sort,
                view.visible_rows.len(),
                view.list_state.clone(),
                view.v_scrollbar.clone(),
                view.h_scroll_handle.clone(),
                view.context_cell.clone(),
                view.grid_focus.clone(),
                view.visible_rows
                    .get(cursor.0)
                    .map(|&raw_row| (raw_row, cursor.1)),
            )
        };
        // Truncated cells reveal their full text on hover; the keyboard
        // cursor reveals it here, so the content never depends on a pointer.
        let cursor_detail = grid_focus
            .is_focused(window)
            .then_some(cursor_raw_row)
            .flatten()
            .and_then(|(raw_row, col)| {
                let value = table.rows.get(raw_row)?.get(col)?.clone();
                let header = table.headers.get(col)?.clone();
                Some((raw_row + 1, header, value))
            });

        let query_active = !filter_entity.read(cx).content().trim().is_empty();
        let total_rows = table.rows.len();
        let total_cols = table.headers.len();
        let stats_label = if query_active {
            tr!(
                "files.table_stats_filtered",
                shown = visible_count,
                total = total_rows,
                cols = total_cols
            )
        } else {
            tr!("files.table_stats", rows = total_rows, cols = total_cols)
        };
        let truncated = table.truncated_rows || table.truncated_cols;
        let filter_focus = filter_entity.read(cx).focus();

        let toolbar = div()
            .h(px(36.0))
            .flex_none()
            .px(px(12.0))
            .flex()
            .items_center()
            .gap(px(10.0))
            .border_b_1()
            .border_color(theme.border)
            .child(
                div().w(px(220.0)).min_w(px(120.0)).flex_shrink(1.0).child(
                    TextField::new(
                        SharedString::from(format!("csv-filter-{relative_path}")),
                        filter_entity,
                    )
                    .track_focus(&filter_focus)
                    .tab_index(0)
                    .icon("icons/search.svg", 13.0)
                    .w_full(),
                ),
            )
            .child(div().flex_1())
            .when(truncated, |row| {
                row.child(
                    div()
                        .text_size(sp(SMALL_UI_FONT_SIZE))
                        .text_color(theme.warning)
                        .child(tr!("files.table_truncated")),
                )
            })
            .child(
                div()
                    .flex_none()
                    .text_size(sp(SMALL_UI_FONT_SIZE))
                    .text_color(theme.text_tertiary)
                    .child(stats_label),
            );

        if table.headers.is_empty() {
            return div()
                .flex_1()
                .min_h_0()
                .min_w_0()
                .flex()
                .flex_col()
                .bg(theme.surface)
                .child(toolbar)
                .child(self.render_right_panel_empty_message(
                    tr!("files.table_empty"),
                    tr!("files.table_empty_description"),
                    cx,
                ));
        }

        let total_width = CSV_GUTTER_WIDTH + table.col_widths.iter().sum::<f32>() + 12.0;
        let mut header_row = div()
            .h(px(CSV_HEADER_HEIGHT))
            .flex_none()
            .min_w_full()
            .w(px(total_width))
            .flex()
            .items_center()
            .bg(theme.overlay)
            .border_b_1()
            .border_color(theme.border)
            .child(
                div()
                    .w(px(CSV_GUTTER_WIDTH))
                    .h_full()
                    .flex_none()
                    .px(px(8.0))
                    .border_r_1()
                    .border_color(theme.border)
                    .flex()
                    .items_center()
                    .justify_end()
                    .font_family(md::render::MONO_FAMILY)
                    .text_size(sp(SMALL_UI_FONT_SIZE))
                    .text_color(theme.text_ghost)
                    .child("#"),
            );

        for (col_index, header_text) in table.headers.iter().enumerate() {
            let col_width = table.col_widths.get(col_index).copied().unwrap_or(120.0);
            let label = if header_text.trim().is_empty() {
                format!("Column {}", col_index + 1)
            } else {
                header_text.clone()
            };
            let sort_dir = sort.and_then(|(col, dir)| (col == col_index).then_some(dir));
            let focus = self
                .transcript_control_focus(format!("csv-header-{relative_path}-{col_index}"), cx);
            let click_path = relative_path.to_owned();
            let key_path = relative_path.to_owned();
            header_row = header_row.child(
                div()
                    .id(SharedString::from(format!(
                        "csv-header-{relative_path}-{col_index}"
                    )))
                    .track_focus(&focus)
                    .tab_index(0)
                    .w(px(col_width))
                    .h_full()
                    .flex_none()
                    .px(px(10.0))
                    .border_r_1()
                    .border_color(theme.border)
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .cursor_default()
                    .hover(|style| style.bg(theme.overlay_strong))
                    .focus_visible(|style| style.border_1().border_color(theme.accent))
                    .tooltip(Tooltip::text(tr!(
                        "files.sort_column",
                        column = label.clone()
                    )))
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .truncate()
                            .text_size(sp(SMALL_UI_FONT_SIZE))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(if sort_dir.is_some() {
                                theme.text
                            } else {
                                theme.text_secondary
                            })
                            .child(label),
                    )
                    .when_some(sort_dir, |cell, dir| {
                        cell.child(icon(
                            match dir {
                                super::artifacts::CsvSortDirection::Asc => "icons/chevron-up.svg",
                                super::artifacts::CsvSortDirection::Desc => {
                                    "icons/chevron-down.svg"
                                }
                            },
                            11.0,
                            theme.text_secondary,
                        ))
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.toggle_csv_sort(&click_path, col_index, cx);
                    }))
                    .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                        if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                            this.toggle_csv_sort(&key_path, col_index, cx);
                            cx.stop_propagation();
                        }
                    })),
            );
        }

        let body: AnyElement = if visible_count == 0 {
            div()
                .flex_1()
                .min_h_0()
                .w_full()
                .flex()
                .flex_col()
                .child(
                    div()
                        .id(SharedString::from(format!(
                            "csv-empty-header-scroll-{relative_path}"
                        )))
                        .w_full()
                        .overflow_x_scroll()
                        .track_scroll(&h_scroll)
                        .child(header_row),
                )
                .child(self.render_right_panel_empty_message(
                    if query_active {
                        tr!("files.table_no_matching_rows")
                    } else {
                        tr!("files.table_empty")
                    },
                    if query_active {
                        String::new()
                    } else {
                        tr!("files.table_empty_description")
                    },
                    cx,
                ))
                .into_any_element()
        } else {
            let entity = cx.entity().downgrade();
            let row_rel_path = relative_path.to_owned();
            let row_table = Arc::clone(&table);
            let row_context_cell = context_cell.clone();
            let col_offsets: Rc<[f32]> = csv_column_offsets(&table.col_widths).into();
            let row_col_offsets = Rc::clone(&col_offsets);
            let row_h_scroll = h_scroll.clone();
            let row_grid_focus = grid_focus.clone();
            let right_panel_pane = self.right_panel_pane.clone();
            let menu_raku = cx.entity().downgrade();
            let csv_menu =
                self.menu_handle_with("csv-preview-cell", cx, move |open, window, cx| {
                    if !open {
                        let _ = menu_raku.update(cx, |this, _| {
                            for editor in this.right_panel_file_editors.values() {
                                if let Some(view) = editor.csv_view.as_ref() {
                                    view.context_cell.set(None);
                                }
                            }
                        });
                    }
                    let pane = right_panel_pane.clone();
                    window.defer(cx, move |_, cx| {
                        pane.update(cx, |_, cx| cx.notify());
                    });
                });
            let key_menu = csv_menu.clone();
            let key_path = relative_path.to_owned();
            let key_col_offsets = Rc::clone(&col_offsets);
            let menu_context_cell = context_cell.clone();
            let menu_table = Arc::clone(&table);
            let menu_display_path = display_path.to_owned();
            let can_side_chat = self.side_chat_parent_session().is_some();
            let menu_weak = cx.entity().downgrade();
            let rows_list = context_menu(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .track_focus(&grid_focus)
                    .tab_index(0)
                    .on_key_down(cx.listener(move |this, event: &KeyDownEvent, window, cx| {
                        if this.handle_csv_grid_key(
                            &key_path,
                            event,
                            &key_col_offsets,
                            &key_menu,
                            window,
                            cx,
                        ) {
                            cx.stop_propagation();
                        }
                    }))
                    .child(
                        list(list_state.clone(), move |visible_index, window, cx| {
                            let grid_focused = row_grid_focus.is_focused(window);
                            let scroll_x = -f32::from(row_h_scroll.offset().x);
                            let viewport = f32::from(row_h_scroll.bounds().size.width);
                            let columns = csv_visible_columns(&row_col_offsets, scroll_x, viewport);
                            entity
                                .upgrade()
                                .map(|entity| {
                                    entity.update(cx, |this, cx| {
                                        this.render_file_csv_row(
                                            &row_rel_path,
                                            &row_table,
                                            visible_index,
                                            total_width,
                                            &row_col_offsets,
                                            columns,
                                            grid_focused,
                                            &row_context_cell,
                                            cx,
                                        )
                                    })
                                })
                                .unwrap_or_else(|| div().h(px(CSV_ROW_HEIGHT)).into_any_element())
                        })
                        .size_full(),
                    ),
                SharedString::from(format!("csv-preview-menu-{relative_path}")),
                &csv_menu,
                move |_| {
                    let Some((raw_row_index, col_index)) = menu_context_cell.get() else {
                        return Vec::new();
                    };
                    let Some(row) = menu_table.rows.get(raw_row_index) else {
                        return Vec::new();
                    };
                    let cell_text = col_index.map(|col| row.get(col).cloned().unwrap_or_default());
                    csv_cell_menu_items(
                        menu_display_path.clone(),
                        raw_row_index + 1,
                        cell_text,
                        &menu_table.headers,
                        row,
                        can_side_chat,
                        menu_weak.clone(),
                    )
                },
            );
            div()
                .flex_1()
                .min_h_0()
                .min_w_0()
                .relative()
                .child(
                    div()
                        .id(SharedString::from(format!("csv-h-scroll-{relative_path}")))
                        .size_full()
                        .overflow_x_scroll()
                        .track_scroll(&h_scroll)
                        .child(
                            div()
                                .min_w_full()
                                .w(px(total_width))
                                .h_full()
                                .flex()
                                .flex_col()
                                .child(header_row)
                                .child(rows_list),
                        ),
                )
                .child(
                    div()
                        .absolute()
                        .top(px(CSV_HEADER_HEIGHT))
                        .bottom_0()
                        .right_0()
                        .w(px(11.0))
                        .child(scrollbar::vertical(&list_state, &v_scrollbar)),
                )
                .into_any_element()
        };

        div()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .flex()
            .flex_col()
            .bg(theme.surface)
            .child(toolbar)
            .child(body)
            .when_some(cursor_detail, |panel, (row_number, header, value)| {
                panel.child(
                    div()
                        .flex_none()
                        .max_h(px(76.0))
                        .overflow_hidden()
                        .px(px(12.0))
                        .py(px(6.0))
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .border_t_1()
                        .border_color(theme.border)
                        .text_size(sp(SMALL_UI_FONT_SIZE))
                        .child(
                            div()
                                .text_color(theme.text_tertiary)
                                .truncate()
                                .child(format!("{header} · {row_number}")),
                        )
                        .child(div().text_color(theme.text).child(value)),
                )
            })
    }

    /// Keyboard operation of the CSV grid: arrows, page and home/end keys
    /// move the cell cursor; `enter`, `space`, or `shift-f10` open the cell's
    /// context menu; `cmd-c` copies the cell. Returns whether it handled the key.
    fn handle_csv_grid_key(
        &mut self,
        relative_path: &str,
        event: &KeyDownEvent,
        col_offsets: &[f32],
        menu: &crate::ui::menu::ContextMenuHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(editor) = self.right_panel_file_editors.get_mut(relative_path) else {
            return false;
        };
        let Some(Ok(table)) = editor.csv.clone() else {
            return false;
        };
        let Some(view) = editor.csv_view.as_mut() else {
            return false;
        };
        let row_count = view.visible_rows.len();
        let col_count = table.headers.len();
        if row_count == 0 || col_count == 0 {
            return false;
        }
        let (row, col) = view.cursor.unwrap_or((0, 0));
        let (row, col) = (row.min(row_count - 1), col.min(col_count - 1));
        let keystroke = &event.keystroke;
        let jump = keystroke.modifiers.platform || keystroke.modifiers.control;
        let h_bounds = view.h_scroll_handle.bounds();
        let page_rows = ((f32::from(h_bounds.size.height) - CSV_HEADER_HEIGHT) / CSV_ROW_HEIGHT)
            .floor()
            .max(1.0) as usize;
        let last_row = row_count - 1;
        let last_col = col_count - 1;
        let next = match keystroke.key.as_str() {
            "up" if jump => (0, col),
            "down" if jump => (last_row, col),
            "up" => (row.saturating_sub(1), col),
            "down" => ((row + 1).min(last_row), col),
            "left" => (row, col.saturating_sub(1)),
            "right" => (row, (col + 1).min(last_col)),
            "pageup" => (row.saturating_sub(page_rows), col),
            "pagedown" => ((row + page_rows).min(last_row), col),
            "home" if jump => (0, 0),
            "end" if jump => (last_row, last_col),
            "home" => (row, 0),
            "end" => (row, last_col),
            "c" if keystroke.modifiers.platform => {
                let raw_row = view.visible_rows[row];
                let text = table.rows[raw_row].get(col).cloned().unwrap_or_default();
                cx.write_to_clipboard(ClipboardItem::new_string(text));
                return true;
            }
            key if matches!(key, "enter" | "space")
                || key == "f10" && keystroke.modifiers.shift =>
            {
                view.cursor = Some((row, col));
                view.context_cell
                    .set(Some((view.visible_rows[row], Some(col))));
                let position = view.list_state.bounds_for_item(row).map(|bounds| {
                    point(
                        bounds.left()
                            + px(CSV_GUTTER_WIDTH + col_offsets.get(col).copied().unwrap_or(0.0))
                            + px(8.0),
                        bounds.bottom(),
                    )
                });
                match position {
                    Some(position) => menu.open_context_menu_at(position, window, cx),
                    None => menu.open_context_menu(window, cx),
                }
                return true;
            }
            _ => return false,
        };
        view.cursor = Some(next);
        view.list_state.scroll_to_reveal_item(next.0);
        // Bring the cursor column fully into the horizontal viewport.
        let viewport = f32::from(h_bounds.size.width);
        if viewport > 0.0 {
            let offset = view.h_scroll_handle.offset();
            let scroll_x = -f32::from(offset.x);
            let total = CSV_GUTTER_WIDTH + col_offsets.last().copied().unwrap_or(0.0) + 12.0;
            let left = if next.1 == 0 {
                0.0
            } else {
                CSV_GUTTER_WIDTH + col_offsets[next.1]
            };
            let right = CSV_GUTTER_WIDTH + col_offsets[next.1 + 1];
            let target = if left < scroll_x {
                left
            } else if right > scroll_x + viewport {
                right - viewport
            } else {
                scroll_x
            }
            .clamp(0.0, (total - viewport).max(0.0));
            if target != scroll_x {
                view.h_scroll_handle
                    .set_offset(point(px(-target), offset.y));
            }
        }
        cx.notify();
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn render_file_csv_row(
        &self,
        relative_path: &str,
        table: &Arc<super::artifacts::CsvTable>,
        visible_index: usize,
        total_width: f32,
        col_offsets: &[f32],
        columns: std::ops::Range<usize>,
        grid_focused: bool,
        context_cell: &Rc<std::cell::Cell<Option<(usize, Option<usize>)>>>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some((raw_row_index, cursor)) = self
            .right_panel_file_editors
            .get(relative_path)
            .and_then(|editor| editor.csv_view.as_ref())
            .and_then(|view| {
                let raw = view.visible_rows.get(visible_index).copied()?;
                Some((raw, view.cursor.unwrap_or((0, 0))))
            })
        else {
            return div().h(px(CSV_ROW_HEIGHT)).into_any_element();
        };
        let Some(row_cells) = table.rows.get(raw_row_index) else {
            return div().h(px(CSV_ROW_HEIGHT)).into_any_element();
        };
        let cursor_col = (grid_focused && cursor.0 == visible_index).then_some(cursor.1);

        let theme = Theme::current(cx);
        let row_number = raw_row_index + 1;
        let gutter_context_cell = context_cell.clone();

        let mut row = div()
            .id(("csv-row", raw_row_index))
            .h(px(CSV_ROW_HEIGHT))
            .min_w_full()
            .w(px(total_width))
            .flex()
            .items_center()
            .border_b_1()
            .border_color(theme.border.opacity(0.6))
            .when(visible_index % 2 == 1, |el| {
                el.bg(theme.overlay.opacity(0.35))
            })
            .hover(|style| style.bg(theme.overlay))
            .child(
                div()
                    .w(px(CSV_GUTTER_WIDTH))
                    .h_full()
                    .flex_none()
                    .px(px(8.0))
                    .border_r_1()
                    .border_color(theme.border.opacity(0.6))
                    .flex()
                    .items_center()
                    .justify_end()
                    .font_family(md::render::MONO_FAMILY)
                    .text_size(sp(12.0))
                    .text_color(theme.text_ghost)
                    .on_mouse_down(MouseButton::Right, move |_, _, _| {
                        gutter_context_cell.set(Some((raw_row_index, None)));
                    })
                    .child(row_number.to_string()),
            );

        // Only the columns in (or next to) the horizontal viewport are built;
        // a spacer stands in for the ones scrolled off to the left, and the
        // row's fixed width covers those off to the right.
        let leading = col_offsets.get(columns.start).copied().unwrap_or(0.0);
        if leading > 0.0 {
            row = row.child(div().w(px(leading)).h_full().flex_none());
        }
        for col_index in columns {
            let col_width = table.col_widths.get(col_index).copied().unwrap_or(120.0);
            let cell_raw: SharedString =
                row_cells.get(col_index).cloned().unwrap_or_default().into();
            let display = if cell_raw.contains(['\r', '\n']) {
                SharedString::from(cell_raw.replace("\r\n", " ").replace(['\r', '\n'], " "))
            } else {
                cell_raw.clone()
            };
            let numeric = table.col_numeric.get(col_index).copied().unwrap_or(false);
            let cell_context_cell = context_cell.clone();
            let click_path = relative_path.to_owned();
            let mut cell = div()
                .id((
                    "csv-cell",
                    raw_row_index * super::artifacts::CSV_MAX_PREVIEW_COLS + col_index,
                ))
                .w(px(col_width))
                .h_full()
                .flex_none()
                .px(px(10.0))
                .border_r_1()
                .border_color(theme.border.opacity(0.6))
                .flex()
                .items_center()
                .when(numeric, |el| el.justify_end())
                .when(cursor_col == Some(col_index), |el| {
                    el.border_1().border_color(theme.accent)
                })
                .cursor_default()
                .on_mouse_down(MouseButton::Right, move |_, _, _| {
                    cell_context_cell.set(Some((raw_row_index, Some(col_index))));
                })
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, window, cx| {
                        let Some(view) = this
                            .right_panel_file_editors
                            .get_mut(&click_path)
                            .and_then(|editor| editor.csv_view.as_mut())
                        else {
                            return;
                        };
                        view.cursor = Some((visible_index, col_index));
                        let focus = view.grid_focus.clone();
                        window.focus(&focus, cx);
                        cx.notify();
                    }),
                )
                .child(
                    div()
                        .min_w_0()
                        .max_w_full()
                        .truncate()
                        .text_size(sp(SMALL_UI_FONT_SIZE))
                        .text_color(theme.text)
                        .child(display),
                );
            if !cell_raw.is_empty() && (cell_raw.contains('\n') || cell_raw.len() > 14) {
                cell = cell.tooltip(Tooltip::text(cell_raw));
            }
            row = row.child(cell);
        }

        row.into_any_element()
    }

    /// Flips the global markdown source/preview mode and persists it, so the
    /// choice follows the user across files and sessions.
    fn toggle_markdown_preview(&mut self, cx: &mut Context<Self>) {
        self.state.markdown_preview = !self.state.markdown_preview;
        if !self.state.markdown_preview {
            self.file_preview_selection.clear();
        }
        self.save();
        cx.notify();
    }

    /// The rendered-markdown alternative to the editor body, shown while the
    /// global preview toggle is on. It renders the editor's current text —
    /// unsaved edits included — with the transcript's markdown engine; the
    /// parse is cached per path, so re-rendering an unchanged document costs
    /// `Rc` clones, not a re-parse. Reads only in-memory editor state: the
    /// render path may not touch the filesystem.
    fn render_file_markdown_preview(
        &mut self,
        relative_path: &str,
        display_path: &str,
        source: MarkdownPreviewSource<'_>,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = Theme::current(cx);
        let palette = MarkdownPalette::from_theme(&theme);
        let mut cache = self.file_preview_markdown.borrow_mut();
        if !matches!(cache.as_ref(), Some((cached, _)) if cached == relative_path) {
            *cache = Some((relative_path.to_owned(), MarkdownView::new()));
            self.file_preview_selection.clear();
        }
        let (_, view) = cache.as_mut().expect("entry ensured above");
        match source {
            MarkdownPreviewSource::Editor(editor_state) => {
                view.set_text(editor_state.read(cx).content(), false);
            }
            MarkdownPreviewSource::Text(text) => view.set_text(text, false),
        }
        let right_panel_pane = self.right_panel_pane.clone();
        // Right panel is a cached pane, so opening or closing the preview
        // context menu needs a pane notify; a window refresh alone keeps the
        // cached card element in place after Copy or dismiss.
        let preview_menu = self.menu_handle_with("file-preview-math", cx, move |_, window, cx| {
            let pane = right_panel_pane.clone();
            window.defer(cx, move |_, cx| {
                pane.update(cx, |_, cx| cx.notify());
            });
        });
        // Typeset like an assistant reply in the transcript: same font, the
        // same size setting, and the same body metrics.
        let ctx = MarkdownCtx::new(
            format!("file-preview-{relative_path}"),
            &palette,
            self.transcript_markdown_metrics(MarkdownMetrics::BODY),
            self.file_preview_selection.clone(),
        )
        .with_font_family(self.fonts.transcript.clone())
        .with_font_fallbacks(self.fonts.fallbacks())
        .with_math_enabled(self.state.render_math)
        .with_context_menu(preview_menu.clone())
        .with_link_handler(self.markdown_link_handler.clone());
        let document = md::render::markdown(view, &ctx);

        let selection_input = {
            let selection = self.file_preview_selection.clone();
            canvas(
                |_, _, _| (),
                move |_, _, window, _| md::render::install_selection_input(window, &selection),
            )
            .absolute()
            .w(px(0.0))
            .h(px(0.0))
        };

        let menu_selection = self.file_preview_selection.clone();
        let menu_display_path = display_path.to_owned();
        let can_side_chat = self.side_chat_parent_session().is_some();
        let menu_raku = cx.entity().downgrade();
        let scroll = div()
            .id(SharedString::from(format!("file-preview-{relative_path}")))
            .size_full()
            .overflow_y_scroll()
            .track_scroll(&self.file_preview_scroll_handle)
            // Painted before the document, so the frame's selection
            // registry holds exactly this frame's text elements.
            .child(md::render::frame_reset(self.file_preview_selection.clone()))
            .child(
                div()
                    .px(px(16.0))
                    .pt(px(14.0))
                    .pb(px(24.0))
                    .text_color(theme.text)
                    .children(document),
            );
        let preview = context_menu(
            div().size_full().child(scroll),
            SharedString::from(format!("file-preview-menu-{relative_path}")),
            &preview_menu,
            move |_| {
                let Some(selected) = menu_selection.selection.borrow().selected_text() else {
                    return Vec::new();
                };
                markdown_preview_menu_items(
                    menu_display_path.clone(),
                    selected,
                    can_side_chat,
                    menu_selection.clone(),
                    menu_raku.clone(),
                )
            },
        );

        div()
            .flex_1()
            .min_h_0()
            .relative()
            .bg(theme.surface)
            .child(preview)
            .child(selection_input)
            .child(scrollbar::vertical(
                &self.file_preview_scroll_handle,
                &self.file_preview_scrollbar,
            ))
    }

    /// Picks up an external edit to a file the user has not modified here.
    ///
    /// Reaches the filesystem, so it queues a background read rather than
    /// blocking; the editor keeps showing its current text until that lands.
    fn reload_right_panel_file_if_clean(&mut self, relative_path: &str, cx: &mut Context<Self>) {
        if self
            .right_panel_file_editors
            .get(relative_path)
            .is_none_or(|editor| editor.dirty)
        {
            return;
        }
        self.read_right_panel_file_into_editor(relative_path.to_owned(), cx);
    }

    pub(super) fn reload_clean_right_panel_file_editors(&mut self, cx: &mut Context<Self>) {
        // Uploaded attachments never change, so one successful read is final;
        // re-fetching them would re-download up to 32 MB per session switch.
        let paths = self
            .right_panel_file_editors
            .iter()
            .filter(|(_, editor)| !editor.dirty)
            .filter(|(_, editor)| {
                editor.attachment.is_none()
                    || !(matches!(editor.pdf_path, Some(Ok(_)))
                        || matches!(editor.image, Some(Ok(_)))
                        || matches!(editor.csv, Some(Ok(_)))
                        || !editor.disk_content.is_empty())
            })
            .map(|(path, _)| path.clone())
            .collect::<Vec<_>>();
        for path in paths {
            self.reload_right_panel_file_if_clean(&path, cx);
        }
    }

    pub(super) fn save_right_panel_file_action(
        &mut self,
        _: &SaveFile,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(relative_path) = self.visible_right_panel_file_path() else {
            return;
        };
        let Some(project_path) = self
            .selected_workspace_path()
            .map(std::path::Path::to_path_buf)
        else {
            return;
        };
        let Some(editor) = self.right_panel_file_editors.get(&relative_path) else {
            return;
        };
        if !editor.writable {
            self.show_toast(if editor.reading {
                tr!("files.could_not_save_opening", path = relative_path)
            } else {
                tr!("files.could_not_save_read_only", path = relative_path)
            });
            cx.notify();
            return;
        }

        let content = editor.state.read(cx).content().to_owned();
        let Some(session_id) = self.state.selected_session else {
            return;
        };
        let epoch = if let Some(editor) = self.right_panel_file_editors.get_mut(&relative_path) {
            editor.reading = false;
            editor.read_epoch += 1;
            editor.read_epoch
        } else {
            return;
        };
        let workspace = raku_client::WorkspaceClient::new(self.daemon.client());
        cx.spawn(async move |raku, cx| {
            let result = cx
                .background_executor()
                .spawn({
                    let project_path = project_path.clone();
                    let relative_path = relative_path.clone();
                    let content = content.clone();
                    async move {
                        match workspace.request(raku_client::WorkspaceOperation::WriteTextFile {
                            root: project_path,
                            relative_path: PathBuf::from(relative_path),
                            content,
                        })? {
                            raku_client::WorkspaceResult::Ack => Ok(()),
                            _ => anyhow::bail!("the daemon returned an invalid file response"),
                        }
                    }
                })
                .await;
            let _ = raku.update(cx, |raku, cx| {
                if raku.state.selected_session != Some(session_id)
                    || raku
                        .selected_workspace_path()
                        .is_none_or(|path| path != project_path)
                {
                    return;
                }
                match result {
                    Ok(()) => {
                        if let Some(editor) = raku.right_panel_file_editors.get_mut(&relative_path)
                            && editor.read_epoch == epoch
                        {
                            let current = editor.state.read(cx).content();
                            editor.disk_content = content.clone();
                            editor.dirty = current != content;
                        }
                    }
                    Err(error) => raku.show_toast(tr!(
                        "files.could_not_save",
                        path = relative_path,
                        error = error.to_string()
                    )),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn render_right_panel_diff(
        &mut self,
        panel_width: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = Theme::current(cx);
        let toolbar = self.render_right_panel_diff_toolbar(cx);
        let content = match self.right_panel_diff_snapshot.clone() {
            Some(snapshot) => {
                let tree_width = fitted_file_tree_width(
                    panel_width,
                    self.right_panel_file_tree_width.max(220.0),
                );
                div()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .flex()
                    .child(self.render_right_panel_unified_diff(snapshot.clone(), cx))
                    .child(
                        div()
                            .w(px(tree_width))
                            .min_w(px(FILE_TREE_MIN_WIDTH))
                            .h_full()
                            .flex_none()
                            .relative()
                            .border_l_1()
                            .border_color(theme.border_strong)
                            .child(self.render_right_panel_diff_tree(window, cx))
                            .child(self.render_panel_resize_handle(
                                "right-panel-diff-tree-resize-handle",
                                PanelResizeTarget::FileTree,
                                cx,
                            )),
                    )
                    .into_any_element()
            }
            None if self.right_panel_diff_loading => self
                .render_right_panel_empty_message(
                    tr!("diff.loading"),
                    tr!("diff.loading_description"),
                    cx,
                )
                .into_any_element(),
            None if self.right_panel_diff_error.is_some() => self
                .render_right_panel_empty_message(
                    tr!("diff.unavailable"),
                    self.right_panel_diff_error.clone().unwrap_or_default(),
                    cx,
                )
                .into_any_element(),
            None => self
                .render_right_panel_empty_message(
                    tr!("diff.no_changes"),
                    tr!("diff.no_changes_description"),
                    cx,
                )
                .into_any_element(),
        };

        div()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .relative()
            .flex()
            .flex_col()
            .child(md::render::frame_reset(
                self.right_panel_diff_selection.clone(),
            ))
            .child(toolbar)
            .child(content)
            .child(self.right_panel_diff_selection_input())
    }

    fn render_right_panel_diff_toolbar(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current(cx);
        let selected = self.right_panel_diff_source;
        let latest_turn = self.latest_review_turn_source();
        let source_label = self.review_diff_source_label(selected);
        let weak = cx.entity().downgrade();
        let handle = self.menu_handle("right-panel-diff-source", cx);
        let source = dropdown_menu(
            MenuChip::new("right-panel-diff-source")
                .label(source_label)
                .height(px(28.0))
                .background(theme.surface)
                .selected(handle.is_open()),
            "right-panel-diff-source-menu",
            &handle,
            MenuAlign::BelowLeft,
            move |_| {
                let mut items = Vec::new();
                let last_turn_source = latest_turn.unwrap_or_default();
                let last_turn_weak = weak.clone();
                items.push(
                    MenuItem::new(tr!("diff.source_last_turn"), move |_, cx| {
                        let _ = last_turn_weak.update(cx, |this, cx| {
                            this.set_right_panel_diff_source(last_turn_source, cx)
                        });
                    })
                    .selected(latest_turn == Some(selected))
                    .disabled(latest_turn.is_none()),
                );
                items.push(MenuItem::Separator);
                for (choice, label) in [
                    (
                        ReviewDiffSource::Uncommitted,
                        tr!("diff.source_uncommitted"),
                    ),
                    (ReviewDiffSource::Unstaged, tr!("diff.source_unstaged")),
                    (ReviewDiffSource::Staged, tr!("diff.source_staged")),
                ] {
                    let choice_weak = weak.clone();
                    items.push(
                        MenuItem::new(label, move |_, cx| {
                            let _ = choice_weak.update(cx, |this, cx| {
                                this.set_right_panel_diff_source(choice, cx)
                            });
                        })
                        .selected(choice == selected),
                    );
                }
                items.push(MenuItem::Separator);
                for (choice, label) in [
                    (ReviewDiffSource::Committed, tr!("diff.source_committed")),
                    (ReviewDiffSource::Branch, tr!("diff.source_branch")),
                ] {
                    let choice_weak = weak.clone();
                    items.push(
                        MenuItem::new(label, move |_, cx| {
                            let _ = choice_weak.update(cx, |this, cx| {
                                this.set_right_panel_diff_source(choice, cx)
                            });
                        })
                        .selected(choice == selected),
                    );
                }
                items
            },
        );

        let (additions, deletions, truncated) = self
            .right_panel_diff_snapshot
            .as_ref()
            .map_or((0, 0, false), |snapshot| {
                (snapshot.additions, snapshot.deletions, snapshot.truncated)
            });
        let refresh_focus = self.transcript_control_focus("right-panel-diff-refresh", cx);
        let refresh_icon: AnyElement = if self.right_panel_diff_loading {
            motion::spin(icon("icons/loader-circle.svg", 12.0, theme.text_tertiary))
        } else {
            icon("icons/rotate-cw.svg", 12.0, theme.text_tertiary).into_any_element()
        };
        let refresh = div()
            .id("right-panel-diff-refresh")
            .track_focus(&refresh_focus)
            .tab_index(0)
            .size(px(28.0))
            .rounded(px(7.0))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .cursor_default()
            .focus_visible(|style| style.border_1().border_color(theme.accent))
            .hover(|style| style.bg(theme.overlay))
            .child(refresh_icon)
            .tooltip(|window, cx| Tooltip::new(tr!("diff.refresh")).build(window, cx))
            .on_click(cx.listener(|this, _, _, cx| this.refresh_right_panel_diff(cx)))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                    this.refresh_right_panel_diff(cx);
                    cx.stop_propagation();
                }
            }));

        div()
            .h(px(44.0))
            .flex_none()
            .px(px(12.0))
            .flex()
            .items_center()
            .gap(px(8.0))
            .border_b_1()
            .border_color(theme.border)
            .child(source)
            .child(
                div()
                    .text_size(sp(SMALL_UI_FONT_SIZE))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.success)
                    .child(format!("+{additions}")),
            )
            .child(
                div()
                    .text_size(sp(SMALL_UI_FONT_SIZE))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.danger)
                    .child(format!("-{deletions}")),
            )
            .when(truncated, |row| {
                row.child(
                    div()
                        .text_size(sp(SMALL_UI_FONT_SIZE))
                        .text_color(theme.warning)
                        .child(tr!("diff.truncated")),
                )
            })
            .child(div().flex_1())
            .child(refresh)
            .into_any_element()
    }

    fn render_right_panel_unified_diff(
        &self,
        snapshot: Arc<ReviewDiffSnapshot>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if snapshot.files.is_empty() {
            return self
                .render_right_panel_empty_message(
                    tr!("diff.no_changes"),
                    tr!("diff.no_changes_description"),
                    cx,
                )
                .into_any_element();
        }
        let sticky_header = self.render_right_panel_diff_sticky_header(&snapshot, cx);
        let entity = cx.entity().downgrade();
        div()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .relative()
            .overflow_hidden()
            .child(
                list(
                    self.right_panel_diff_list_state.clone(),
                    move |index, _window, cx| {
                        entity
                            .upgrade()
                            .map(|entity| {
                                entity.update(cx, |this, cx| {
                                    this.render_right_panel_diff_line(index, cx)
                                })
                            })
                            .unwrap_or_else(|| div().into_any_element())
                    },
                )
                .size_full(),
            )
            .when_some(sticky_header, |container, header| container.child(header))
            .child(scrollbar::vertical(
                &self.right_panel_diff_list_state,
                &self.right_panel_diff_scrollbar,
            ))
            .into_any_element()
    }

    fn render_right_panel_diff_sticky_header(
        &self,
        snapshot: &ReviewDiffSnapshot,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let scroll_top = self.right_panel_diff_list_state.logical_scroll_top();
        let (header_index, next_header_index) = snapshot.file_headers_around(scroll_top.item_ix)?;
        let needs_sticky = header_index < scroll_top.item_ix
            || (header_index == scroll_top.item_ix && scroll_top.offset_in_item > px(0.));
        if !needs_sticky {
            return None;
        }

        let line = snapshot.lines.get(header_index)?;
        let file = snapshot.files.get(line.file_index)?;
        let top_offset = next_header_index
            .and_then(|next_header_index| {
                let bounds = self
                    .right_panel_diff_list_state
                    .bounds_for_item(next_header_index)?;
                let viewport = self.right_panel_diff_list_state.viewport_bounds();
                let y_in_viewport = bounds.origin.y - viewport.origin.y;
                (y_in_viewport < bounds.size.height).then_some(y_in_viewport - bounds.size.height)
            })
            .unwrap_or(px(0.));

        Some(
            div()
                .absolute()
                .top(top_offset)
                .left_0()
                .w_full()
                .child(self.render_right_panel_diff_file_header(header_index, file, true, cx))
                .into_any_element(),
        )
    }

    fn render_right_panel_diff_file_header(
        &self,
        index: usize,
        file: &crate::review_diff::File,
        sticky: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::current(cx);
        let id_prefix = if sticky {
            "review-diff-sticky-file"
        } else {
            "review-diff-file"
        };
        div()
            .id(SharedString::from(format!("{id_prefix}-{index}")))
            .w_full()
            .min_w_0()
            .h(px(REVIEW_DIFF_FILE_HEADER_HEIGHT))
            .px(px(12.0))
            .flex()
            .items_center()
            .gap(px(8.0))
            .border_b_1()
            .border_color(theme.border)
            .bg(theme.surface)
            .when(sticky, |header| header.block_mouse_except_scroll())
            .child(file_icon(file_icon_for_path(&file.path), 14.0))
            .child(
                div()
                    .id(SharedString::from(format!("{id_prefix}-path-{index}")))
                    .min_w_0()
                    .flex_1()
                    .truncate()
                    .text_size(sp(SMALL_UI_FONT_SIZE))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.text_secondary)
                    .tooltip(Tooltip::text(file.path.clone()))
                    .child(file.path.clone()),
            )
            .child(
                div()
                    .text_size(sp(SMALL_UI_FONT_SIZE))
                    .text_color(theme.success)
                    .child(format!("+{}", file.additions)),
            )
            .child(
                div()
                    .text_size(sp(SMALL_UI_FONT_SIZE))
                    .text_color(theme.danger)
                    .child(format!("-{}", file.deletions)),
            )
            .into_any_element()
    }

    fn render_right_panel_diff_line(&self, index: usize, cx: &mut Context<Self>) -> AnyElement {
        let Some(snapshot) = self.right_panel_diff_snapshot.as_ref() else {
            return div().into_any_element();
        };
        let Some(line) = snapshot.lines.get(index) else {
            return div().into_any_element();
        };
        let Some(file) = snapshot.files.get(line.file_index) else {
            return div().into_any_element();
        };
        let theme = Theme::current(cx);
        let style = DiffRowStyle::review(self.state.code_font_size);
        // Chrome rows keep their gutters flush with the code rows'.
        let gutter_width = style.gutter_width();

        match &line.kind {
            crate::review_diff::LineKind::FileHeader => {
                self.render_right_panel_diff_file_header(index, file, false, cx)
            }
            crate::review_diff::LineKind::Gap(gap) => {
                let expandable = gap.is_expandable();
                let chunked = gap.count() > crate::review_diff::DEFAULT_EXPANSION_LINE_COUNT as u32;
                let directions = review_diff_gap_directions(gap.position, chunked);
                let two_directions = directions.len() > 1;
                let gutter = div()
                    .w(px(gutter_width))
                    .h_full()
                    .flex_none()
                    .flex()
                    .when(two_directions, |gutter| gutter.flex_col())
                    .border_r_1()
                    .border_color(theme.border)
                    .bg(theme.overlay)
                    .when(expandable, |mut gutter| {
                        for (button_index, direction) in directions.iter().copied().enumerate() {
                            gutter = gutter.child(self.render_right_panel_diff_gap_action(
                                index,
                                gap.id,
                                direction,
                                review_diff_gap_icon_path(direction),
                                review_diff_gap_tooltip(direction),
                                two_directions,
                                two_directions && button_index == 0,
                                cx,
                            ));
                        }
                        gutter
                    });
                let label_focus = self
                    .transcript_control_focus(format!("right-panel-diff-gap-{}-label", gap.id), cx);
                let label = div()
                    .id(SharedString::from(format!(
                        "right-panel-diff-gap-{}-label",
                        gap.id
                    )))
                    .track_focus(&label_focus)
                    .h_full()
                    .min_w_0()
                    .flex_1()
                    .px(px(12.0))
                    .flex()
                    .items_center()
                    .bg(theme.overlay)
                    .child(tr!("diff.unmodified_lines", count = gap.count()))
                    .when(expandable, |label| {
                        label
                            .tab_index(0)
                            .cursor_default()
                            .focus_visible(|style| style.border_1().border_color(theme.accent))
                            .hover(|style| {
                                style
                                    .bg(theme.overlay_strong)
                                    .text_color(theme.text_secondary)
                            })
                            .active(|style| style.bg(theme.overlay))
                            .tooltip(Tooltip::text(tr!("diff.expand_context")))
                            .on_click(cx.listener(move |this, event: &gpui::ClickEvent, _, cx| {
                                let direction = if event.modifiers().shift {
                                    crate::review_diff::ExpansionDirection::All
                                } else {
                                    crate::review_diff::ExpansionDirection::Both
                                };
                                this.expand_right_panel_diff_gap(index, direction, cx);
                                cx.stop_propagation();
                            }))
                            .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                                if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                                    let direction = if event.keystroke.modifiers.shift {
                                        crate::review_diff::ExpansionDirection::All
                                    } else {
                                        crate::review_diff::ExpansionDirection::Both
                                    };
                                    this.expand_right_panel_diff_gap(index, direction, cx);
                                    cx.stop_propagation();
                                }
                            }))
                    });
                div()
                    .h(px(32.0))
                    .w_full()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .text_size(sp(SMALL_UI_FONT_SIZE))
                    .text_color(theme.text_tertiary)
                    .child(gutter)
                    .child(label)
                    .into_any_element()
            }
            crate::review_diff::LineKind::HunkHeader => div()
                .min_h(px(24.0))
                .w_full()
                .min_w_0()
                .flex()
                .items_stretch()
                .font_family(md::render::MONO_FAMILY)
                .text_size(sp(SMALL_UI_FONT_SIZE))
                .line_height(px(16.0))
                .text_color(theme.text_tertiary)
                .child(
                    div()
                        .w(px(gutter_width))
                        .min_h(px(24.0))
                        .self_stretch()
                        .flex_none()
                        .border_r_1()
                        .border_color(theme.border)
                        .bg(theme.overlay),
                )
                .child(
                    div()
                        .min_h(px(24.0))
                        .min_w_0()
                        .flex_1()
                        .px(px(12.0))
                        .py(px(4.0))
                        .flex()
                        .items_start()
                        .overflow_hidden()
                        .whitespace_normal()
                        .bg(theme.overlay)
                        .child(line.content.clone()),
                )
                .into_any_element(),
            crate::review_diff::LineKind::Meta => div()
                .min_h(px(24.0))
                .w_full()
                .min_w_0()
                .flex()
                .items_stretch()
                .font_family(md::render::MONO_FAMILY)
                .text_size(sp(SMALL_UI_FONT_SIZE))
                .line_height(px(16.0))
                .text_color(theme.text_tertiary)
                .child(
                    div()
                        .w(px(gutter_width))
                        .min_h(px(24.0))
                        .self_stretch()
                        .flex_none(),
                )
                .child(
                    div()
                        .min_h(px(24.0))
                        .min_w_0()
                        .flex_1()
                        .py(px(4.0))
                        .overflow_hidden()
                        .whitespace_normal()
                        .pr(px(10.0))
                        .child(line.content.clone()),
                )
                .into_any_element(),
            crate::review_diff::LineKind::Context
            | crate::review_diff::LineKind::Addition
            | crate::review_diff::LineKind::Deletion => render_diff_code_row(
                line,
                index,
                "review-diff",
                &self.right_panel_diff_selection,
                style,
                &theme,
            ),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_right_panel_diff_gap_action(
        &self,
        line_index: usize,
        gap_id: u64,
        direction: crate::review_diff::ExpansionDirection,
        icon_path: &'static str,
        tooltip: String,
        compact_half: bool,
        border_bottom: bool,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let theme = Theme::current(cx);
        let direction_name = match direction {
            crate::review_diff::ExpansionDirection::Start => "start",
            crate::review_diff::ExpansionDirection::End => "end",
            crate::review_diff::ExpansionDirection::Both => "both",
            crate::review_diff::ExpansionDirection::All => "all",
        };
        let focus = self.transcript_control_focus(
            format!("right-panel-diff-gap-{gap_id}-button-{direction_name}"),
            cx,
        );
        div()
            .id(SharedString::from(format!(
                "right-panel-diff-gap-{gap_id}-button-{direction_name}"
            )))
            .track_focus(&focus)
            .tab_index(0)
            .w_full()
            .h_full()
            .min_w_0()
            .flex_1()
            .flex()
            .items_center()
            .justify_center()
            .cursor_default()
            .when(compact_half, |button| button.h(px(16.0)).flex_none())
            .when(border_bottom, |button| {
                button.border_b_1().border_color(theme.border)
            })
            .focus_visible(|style| style.border_1().border_color(theme.accent))
            .hover(|style| style.bg(theme.overlay_strong))
            .active(|style| style.bg(theme.overlay))
            .tooltip(Tooltip::text(tooltip))
            .child(icon(icon_path, 11.0, theme.text_tertiary))
            .on_click(cx.listener(move |this, event: &gpui::ClickEvent, _, cx| {
                let direction = if event.modifiers().shift {
                    crate::review_diff::ExpansionDirection::All
                } else {
                    direction
                };
                this.expand_right_panel_diff_gap(line_index, direction, cx);
                cx.stop_propagation();
            }))
            .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                    let direction = if event.keystroke.modifiers.shift {
                        crate::review_diff::ExpansionDirection::All
                    } else {
                        direction
                    };
                    this.expand_right_panel_diff_gap(line_index, direction, cx);
                    cx.stop_propagation();
                }
            }))
    }

    fn expand_right_panel_diff_gap(
        &mut self,
        line_index: usize,
        direction: crate::review_diff::ExpansionDirection,
        cx: &mut Context<Self>,
    ) {
        let expansion = self
            .right_panel_diff_snapshot
            .as_mut()
            .and_then(|snapshot| Arc::make_mut(snapshot).expand_gap(line_index, direction));
        let Some(expansion) = expansion else {
            return;
        };
        self.right_panel_diff_list_state
            .splice(line_index..line_index + 1, expansion.replacement_count);
        cx.notify();
    }

    /// One listener set covers every selectable code line registered while
    /// the virtualized Review list paints this frame.
    fn right_panel_diff_selection_input(&self) -> impl IntoElement {
        let selection = self.right_panel_diff_selection.clone();
        canvas(
            |_, _, _| (),
            move |_, _, window, _| md::render::install_selection_input(window, &selection),
        )
        .absolute()
        .w(px(0.0))
        .h(px(0.0))
    }

    fn render_right_panel_diff_tree(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let theme = Theme::current(cx);
        let focus = self.transcript_control_focus("right-panel-diff-tree", cx);
        let tree_focused = focus.is_focused(window);
        let entity = cx.entity().downgrade();
        div()
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .child(
                div()
                    .h(px(44.0))
                    .flex_none()
                    .px(px(8.0))
                    .flex()
                    .items_center()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        TextField::new(
                            "right-panel-diff-filter",
                            self.right_panel_diff_filter.clone(),
                        )
                        .icon("icons/search.svg", 13.0)
                        .w_full(),
                    ),
            )
            .child(
                div()
                    .id("right-panel-diff-tree")
                    .track_focus(&focus)
                    .tab_index(0)
                    .key_context("ReviewDiffTree")
                    .flex_1()
                    .min_h_0()
                    .relative()
                    .focus_visible(|style| style.border_1().border_color(theme.accent))
                    .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                        this.right_panel_diff_tree_key_down(event, window, cx)
                    }))
                    .child(
                        list(
                            self.right_panel_diff_tree_list_state.clone(),
                            move |index, _window, cx| {
                                entity
                                    .upgrade()
                                    .map(|entity| {
                                        entity.update(cx, |this, cx| {
                                            this.render_right_panel_diff_tree_row(
                                                index,
                                                tree_focused,
                                                cx,
                                            )
                                        })
                                    })
                                    .unwrap_or_else(|| div().into_any_element())
                            },
                        )
                        .size_full()
                        .py(px(4.0)),
                    )
                    .child(scrollbar::vertical(
                        &self.right_panel_diff_tree_list_state,
                        &self.right_panel_diff_tree_scrollbar,
                    )),
            )
    }

    fn render_right_panel_diff_tree_row(
        &self,
        index: usize,
        tree_focused: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(row) = self.right_panel_diff_tree_rows.borrow().get(index).cloned() else {
            return div().h(px(30.0)).into_any_element();
        };
        let theme = Theme::current(cx);
        let cursor = tree_focused && self.right_panel_diff_tree_cursor == Some(index);
        match row {
            ReviewDiffTreeRow::Directory {
                path,
                name,
                depth,
                expanded,
            } => div()
                .w_full()
                .h(px(30.0))
                .px(px(6.0))
                .flex()
                .items_center()
                .child(
                    div()
                        .id(SharedString::from(format!("review-diff-directory-{path}")))
                        .h(px(26.0))
                        .flex_1()
                        .min_w_0()
                        .pl(px(7.0 + depth as f32 * 14.0))
                        .pr(px(7.0))
                        .rounded(px(5.0))
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .cursor_default()
                        .when(cursor, |row| row.bg(theme.overlay_strong))
                        .when(!cursor, |row| row.hover(|row| row.bg(theme.overlay)))
                        .child(icon(
                            if expanded {
                                "icons/chevron-down.svg"
                            } else {
                                "icons/chevron-right.svg"
                            },
                            10.0,
                            theme.text_ghost,
                        ))
                        .child(icon("icons/folder.svg", 13.0, theme.text_tertiary))
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .truncate()
                                .text_size(sp(SMALL_UI_FONT_SIZE))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.text_secondary)
                                .child(name),
                        )
                        .on_click(cx.listener(move |this, _, window, cx| {
                            let focus = this.transcript_control_focus("right-panel-diff-tree", cx);
                            focus.focus(window, cx);
                            this.right_panel_diff_tree_cursor = Some(index);
                            this.toggle_right_panel_diff_directory(path.clone(), cx);
                        })),
                )
                .into_any_element(),
            ReviewDiffTreeRow::File { file_index, depth } => {
                let Some(snapshot) = self.right_panel_diff_snapshot.as_ref() else {
                    return div().h(px(30.0)).into_any_element();
                };
                let Some(file) = snapshot.files.get(file_index) else {
                    return div().h(px(30.0)).into_any_element();
                };
                let path = file.path.clone();
                let name = path.rsplit('/').next().unwrap_or(&path).to_owned();
                let selected = self.right_panel_diff_selected_file == Some(file_index);
                let (status, status_color) = match file.status {
                    crate::review_diff::FileStatus::Added => ("A", theme.success),
                    crate::review_diff::FileStatus::Deleted => ("D", theme.danger),
                    crate::review_diff::FileStatus::Binary => ("B", theme.warning),
                    crate::review_diff::FileStatus::Modified => ("M", theme.warning),
                };
                div()
                    .w_full()
                    .h(px(30.0))
                    .px(px(6.0))
                    .flex()
                    .items_center()
                    .child(
                        div()
                            .id(SharedString::from(format!("review-diff-tree-file-{path}")))
                            .h(px(26.0))
                            .flex_1()
                            .min_w_0()
                            .pl(px(23.0 + depth as f32 * 14.0))
                            .pr(px(7.0))
                            .rounded(px(5.0))
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .cursor_default()
                            .when(selected && cursor, |row| row.bg(theme.overlay_strong))
                            .when(selected ^ cursor, |row| row.bg(theme.overlay))
                            .when(!selected && !cursor, |row| {
                                row.hover(|row| row.bg(theme.overlay))
                            })
                            .child(file_icon(file_icon_for_path(&path), 13.0))
                            .child(
                                div()
                                    .id(SharedString::from(format!(
                                        "review-diff-tree-file-path-{file_index}"
                                    )))
                                    .min_w_0()
                                    .flex_1()
                                    .truncate()
                                    .text_size(sp(SMALL_UI_FONT_SIZE))
                                    .text_color(if selected {
                                        theme.text
                                    } else {
                                        theme.text_secondary
                                    })
                                    .tooltip(Tooltip::text(path.clone()))
                                    .child(name),
                            )
                            .child(
                                div()
                                    .w(px(18.0))
                                    .h(px(18.0))
                                    .flex_none()
                                    .rounded(px(4.0))
                                    .border_1()
                                    .border_color(status_color.opacity(0.65))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_size(sp(SMALL_UI_FONT_SIZE))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(status_color)
                                    .child(status),
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                let focus =
                                    this.transcript_control_focus("right-panel-diff-tree", cx);
                                focus.focus(window, cx);
                                this.right_panel_diff_tree_cursor = Some(index);
                                this.select_right_panel_diff_file(file_index, cx);
                            })),
                    )
                    .into_any_element()
            }
        }
    }

    fn render_right_panel_empty_message(
        &self,
        title: String,
        description: String,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = Theme::current(cx);
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .pb(px(32.0))
            .child(
                div()
                    .text_size(sp(13.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.text)
                    .child(title),
            )
            .child(
                div()
                    .mt(px(6.0))
                    .max_w(px(300.0))
                    .text_center()
                    .text_size(sp(SMALL_UI_FONT_SIZE))
                    .line_height(sp(17.0))
                    .text_color(theme.text_tertiary)
                    .child(description),
            )
    }

    /// Re-reads whichever workspace surface is on screen.
    pub(super) fn refresh_workspace_surfaces(&mut self, cx: &mut Context<Self>) {
        match self.active_right_panel_surface() {
            Some(RightPanelSurface::Diff) => self.refresh_right_panel_diff(cx),
            Some(RightPanelSurface::Files | RightPanelSurface::File(_)) => {
                self.refresh_right_panel_working_tree(cx)
            }
            _ => {}
        }
    }

    pub(super) fn sync_right_panel_files_filter(&mut self, cx: &mut Context<Self>) {
        self.right_panel_files_filter_generation =
            self.right_panel_files_filter_generation.wrapping_add(1);
        let generation = self.right_panel_files_filter_generation;
        let filter = self
            .right_panel_files_filter
            .read(cx)
            .content()
            .trim()
            .to_owned();
        if filter.is_empty() {
            self.right_panel_filtered_working_tree = None;
            self.reset_right_panel_files_list(self.right_panel_working_tree.len());
            return;
        }
        let Some(root) = self.selected_workspace_path().map(Path::to_owned) else {
            self.right_panel_filtered_working_tree = Some(Vec::new());
            self.reset_right_panel_files_list(0);
            return;
        };
        if self.mention_file_index_path.as_ref() != Some(&root) || self.mention_file_index_loading {
            self.right_panel_filtered_working_tree = None;
            self.reset_right_panel_files_list(0);
            self.refresh_composer_sources(cx);
            return;
        }
        let files = self.mention_file_index.clone();
        let collapsed = self.right_panel_files_filter_collapsed_paths.clone();
        cx.spawn(async move |raku, cx| {
            let entries = cx
                .background_executor()
                .spawn({
                    let root = root.clone();
                    async move { filtered_working_tree_entries(&root, &files, &filter, &collapsed) }
                })
                .await;
            raku.update(cx, |raku, cx| {
                if raku.right_panel_files_filter_generation == generation
                    && raku
                        .selected_workspace_path()
                        .is_some_and(|path| path == root)
                {
                    raku.reset_right_panel_files_list(entries.len());
                    raku.right_panel_filtered_working_tree = Some(entries);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// Re-walks the project's working tree.
    ///
    /// `read_dir` plus a `stat` per entry, recursively over expanded
    /// directories — filesystem I/O, so it runs on the background executor and
    /// the panel keeps drawing the previous listing until the result lands.
    /// Called when the tree's inputs change, never from a frame.
    fn refresh_right_panel_working_tree(&mut self, cx: &mut Context<Self>) {
        self.sync_right_panel_files_filter(cx);
        let Some(project_path) = self
            .selected_workspace_path()
            .map(std::path::Path::to_path_buf)
        else {
            self.right_panel_working_tree.clear();
            self.reset_right_panel_files_list(0);
            return;
        };
        // The tree on disk moves under us, and the expanded set may just have
        // changed, so a cached listing is only good until something asks again.
        self.working_trees.invalidate(&project_path);
        match self.working_trees.read(&project_path) {
            Query::Ready(entries) => {
                self.right_panel_working_tree = (*entries).clone();
                if self
                    .right_panel_files_filter
                    .read(cx)
                    .content()
                    .trim()
                    .is_empty()
                {
                    self.reset_right_panel_files_list(entries.len());
                }
            }
            Query::Pending => {}
            Query::Missing(token) => {
                let expanded = self.right_panel_expanded_paths.clone();
                let workspace = raku_client::WorkspaceClient::new(self.daemon.client());
                cx.spawn(async move |raku, cx| {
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
                    raku.update(cx, |raku, cx| {
                        if raku.working_trees.fulfill(token, entries.clone())
                            && raku
                                .selected_workspace_path()
                                .is_some_and(|path| path == project_path)
                        {
                            raku.right_panel_working_tree = entries;
                            if raku
                                .right_panel_files_filter
                                .read(cx)
                                .content()
                                .trim()
                                .is_empty()
                            {
                                raku.reset_right_panel_files_list(
                                    raku.right_panel_working_tree.len(),
                                );
                            }
                            cx.notify();
                        }
                    })
                    .ok();
                })
                .detach();
            }
        }
    }

    fn latest_review_turn_source(&self) -> Option<ReviewDiffSource> {
        let session = self.selected_session()?;
        session
            .turns
            .iter()
            .rev()
            .find(|turn| {
                turn.turn_count > 0
                    && turn
                        .checkpoint
                        .as_ref()
                        .is_some_and(|checkpoint| checkpoint.status == CheckpointStatus::Ready)
            })
            .map(|turn| ReviewDiffSource::LastTurn {
                session_id: session.id,
                turn_id: turn.id,
                turn_count: turn.turn_count,
            })
    }

    fn review_diff_source_label(&self, source: ReviewDiffSource) -> String {
        match source {
            ReviewDiffSource::LastTurn { .. }
                if self.latest_review_turn_source() == Some(source) =>
            {
                tr!("diff.source_last_turn")
            }
            ReviewDiffSource::LastTurn { turn_count, .. } => {
                tr!("diff.source_turn", turn = turn_count)
            }
            ReviewDiffSource::Uncommitted => tr!("diff.source_uncommitted"),
            ReviewDiffSource::Unstaged => tr!("diff.source_unstaged"),
            ReviewDiffSource::Staged => tr!("diff.source_staged"),
            ReviewDiffSource::Committed => tr!("diff.source_committed"),
            ReviewDiffSource::Branch => tr!("diff.source_branch"),
        }
    }

    pub(super) fn set_right_panel_diff_source(
        &mut self,
        source: ReviewDiffSource,
        cx: &mut Context<Self>,
    ) {
        if self.right_panel_diff_source != source {
            self.right_panel_diff_reveal_path = None;
            self.right_panel_diff_selection.clear();
            self.right_panel_diff_source = source;
            self.right_panel_diff_snapshot = None;
            self.right_panel_diff_error = None;
            self.right_panel_diff_selected_file = None;
            self.right_panel_diff_expanded_paths.clear();
            self.right_panel_diff_tree_cursor = None;
            self.right_panel_diff_tree_rows.borrow_mut().clear();
            self.right_panel_diff_tree_list_state.reset(0);
            self.right_panel_diff_list_state.reset(0);
        }
        self.open_right_panel_surface(RightPanelSurface::Diff, cx);
    }

    /// Captures one stable Git range and turns it into render-ready rows. Git,
    /// patch parsing, and syntax tokenization all stay off the UI thread; the
    /// generation check prevents an old source or session from landing late.
    fn refresh_right_panel_diff(&mut self, cx: &mut Context<Self>) {
        let Some(session_id) = self.state.selected_session else {
            self.right_panel_diff_selection.clear();
            self.right_panel_diff_snapshot = None;
            self.right_panel_diff_loading = false;
            self.right_panel_diff_error = Some(tr!("diff.unavailable"));
            return;
        };
        let Some(project_path) = self
            .selected_workspace_path()
            .map(std::path::Path::to_path_buf)
        else {
            self.right_panel_diff_selection.clear();
            self.right_panel_diff_snapshot = None;
            self.right_panel_diff_loading = false;
            self.right_panel_diff_error = Some(tr!("diff.unavailable"));
            return;
        };

        self.right_panel_diff_generation = self.right_panel_diff_generation.wrapping_add(1);
        let generation = self.right_panel_diff_generation;
        let source = self.right_panel_diff_source;
        let had_snapshot = self.right_panel_diff_snapshot.is_some();
        let previous_directories = self
            .right_panel_diff_snapshot
            .as_ref()
            .map_or_else(HashSet::new, |snapshot| {
                review_diff_directory_paths(&snapshot.files)
            });
        let selected_path = self.right_panel_diff_selected_file.and_then(|index| {
            self.right_panel_diff_snapshot
                .as_ref()
                .and_then(|snapshot| snapshot.files.get(index))
                .map(|file| file.path.clone())
        });
        self.right_panel_diff_loading = true;
        self.right_panel_diff_error = None;
        cx.notify();

        let workspace = raku_client::WorkspaceClient::new(self.daemon.client());
        cx.spawn(async move |raku, cx| {
            let result = cx
                .background_executor()
                .spawn({
                    let project_path = project_path.clone();
                    async move {
                        match workspace.request(
                            raku_client::WorkspaceOperation::CollectReviewDiff {
                                cwd: project_path,
                                source: crate::review_diff::wire_source(source),
                            },
                        )? {
                            raku_client::WorkspaceResult::ReviewDiff { data } => {
                                Ok(crate::review_diff::parse_collected(
                                    source,
                                    &data.numstat,
                                    &data.patch,
                                    data.complete_context,
                                ))
                            }
                            _ => anyhow::bail!("the daemon returned an invalid diff response"),
                        }
                    }
                })
                .await;
            raku.update(cx, |raku, cx| {
                let still_current = raku.state.selected_session == Some(session_id)
                    && raku.right_panel_diff_generation == generation
                    && raku.right_panel_diff_source == source
                    && raku
                        .selected_workspace_path()
                        .is_some_and(|path| path == project_path);
                if !still_current {
                    return;
                }

                raku.right_panel_diff_loading = false;
                match result {
                    Ok(snapshot) => {
                        raku.right_panel_diff_selection.clear();
                        let directories = review_diff_directory_paths(&snapshot.files);
                        if had_snapshot {
                            raku.right_panel_diff_expanded_paths
                                .retain(|path| directories.contains(path));
                            raku.right_panel_diff_expanded_paths
                                .extend(directories.difference(&previous_directories).cloned());
                        } else {
                            raku.right_panel_diff_expanded_paths = directories;
                        }
                        raku.right_panel_diff_selected_file = selected_path
                            .as_deref()
                            .and_then(|path| {
                                snapshot.files.iter().position(|file| file.path == path)
                            })
                            .or_else(|| (!snapshot.files.is_empty()).then_some(0));
                        let reveal = raku.right_panel_diff_reveal_path.take().and_then(|path| {
                            snapshot.files.iter().position(|file| file.path == path)
                        });
                        let line_count = snapshot.lines.len();
                        raku.right_panel_diff_snapshot = Some(Arc::new(snapshot));
                        raku.right_panel_diff_error = None;
                        raku.right_panel_diff_list_state.reset(line_count);
                        if let Some(file_index) = reveal {
                            raku.select_right_panel_diff_file(file_index, cx);
                        }
                        raku.sync_right_panel_diff_tree_rows(cx);
                    }
                    Err(error) => {
                        let message = error.to_string();
                        if raku.right_panel_diff_snapshot.is_some() {
                            raku.show_toast(tr!("diff.refresh_failed", error = message));
                        } else {
                            raku.right_panel_diff_error = Some(message);
                        }
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub(super) fn sync_right_panel_diff_tree_rows(&mut self, cx: &mut Context<Self>) {
        let filter = self.right_panel_diff_filter.read(cx).content().to_owned();
        let previous_cursor_row = self
            .right_panel_diff_tree_cursor
            .and_then(|index| self.right_panel_diff_tree_rows.borrow().get(index).cloned());
        let rows = self
            .right_panel_diff_snapshot
            .as_ref()
            .map_or_else(Vec::new, |snapshot| {
                review_diff_tree_rows(
                    &snapshot.files,
                    &self.right_panel_diff_expanded_paths,
                    &filter,
                )
            });
        let cursor = previous_cursor_row
            .as_ref()
            .and_then(|previous| {
                rows.iter().position(|row| match (previous, row) {
                    (
                        ReviewDiffTreeRow::Directory { path: left, .. },
                        ReviewDiffTreeRow::Directory { path: right, .. },
                    ) => left == right,
                    (
                        ReviewDiffTreeRow::File {
                            file_index: left, ..
                        },
                        ReviewDiffTreeRow::File {
                            file_index: right, ..
                        },
                    ) => left == right,
                    _ => false,
                })
            })
            .or_else(|| {
                self.right_panel_diff_selected_file.and_then(|selected| {
                    rows.iter().position(|row| {
                        matches!(
                            row,
                            ReviewDiffTreeRow::File { file_index, .. }
                                if *file_index == selected
                        )
                    })
                })
            })
            .or_else(|| (!rows.is_empty()).then_some(0));
        let row_count = rows.len();
        *self.right_panel_diff_tree_rows.borrow_mut() = rows;
        self.right_panel_diff_tree_cursor = cursor;
        self.right_panel_diff_tree_list_state
            .reset_with_uniform_height(row_count, px(30.0));
    }

    fn toggle_right_panel_diff_directory(&mut self, path: String, cx: &mut Context<Self>) {
        if !self.right_panel_diff_expanded_paths.remove(&path) {
            self.right_panel_diff_expanded_paths.insert(path);
        }
        self.sync_right_panel_diff_tree_rows(cx);
        cx.notify();
    }

    fn select_right_panel_diff_file(&mut self, file_index: usize, cx: &mut Context<Self>) {
        self.right_panel_diff_selected_file = Some(file_index);
        if let Some(line) = self
            .right_panel_diff_snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.files.get(file_index))
            .and_then(|file| file.diff_line)
        {
            // `scroll_to_reveal_item` bottom-aligns targets below the viewport,
            // which can reveal only the file header and leave its diff body
            // off-screen. A tree selection is an explicit jump, so top-anchor
            // the header and expose the content immediately below it.
            self.right_panel_diff_list_state
                .scroll_to(gpui::ListOffset {
                    item_ix: line,
                    offset_in_item: px(0.0),
                });
        }
        cx.notify();
    }

    fn right_panel_diff_tree_key_down(
        &mut self,
        event: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let rows = self.right_panel_diff_tree_rows.borrow().clone();
        if rows.is_empty() {
            return;
        }
        let current = self
            .right_panel_diff_tree_cursor
            .filter(|index| *index < rows.len())
            .unwrap_or(0);
        let key = event.keystroke.key.as_str();
        let target = match key {
            "up" => Some(current.saturating_sub(1)),
            "down" => Some((current + 1).min(rows.len() - 1)),
            "home" => Some(0),
            "end" => Some(rows.len() - 1),
            "left" => match &rows[current] {
                ReviewDiffTreeRow::Directory {
                    path,
                    expanded: true,
                    ..
                } => {
                    self.toggle_right_panel_diff_directory(path.clone(), cx);
                    None
                }
                ReviewDiffTreeRow::Directory { depth, .. }
                | ReviewDiffTreeRow::File { depth, .. } => {
                    rows[..current].iter().rposition(|row| {
                        matches!(
                            row,
                            ReviewDiffTreeRow::Directory {
                                depth: parent_depth,
                                ..
                            } if *parent_depth < *depth
                        )
                    })
                }
            },
            "right" => match &rows[current] {
                ReviewDiffTreeRow::Directory {
                    path,
                    expanded: false,
                    ..
                } => {
                    self.toggle_right_panel_diff_directory(path.clone(), cx);
                    None
                }
                ReviewDiffTreeRow::Directory { depth, .. }
                    if rows.get(current + 1).is_some_and(|row| match row {
                        ReviewDiffTreeRow::Directory {
                            depth: child_depth, ..
                        }
                        | ReviewDiffTreeRow::File {
                            depth: child_depth, ..
                        } => child_depth > depth,
                    }) =>
                {
                    Some(current + 1)
                }
                _ => None,
            },
            "enter" | "space" => {
                match &rows[current] {
                    ReviewDiffTreeRow::Directory { path, .. } => {
                        self.toggle_right_panel_diff_directory(path.clone(), cx)
                    }
                    ReviewDiffTreeRow::File { file_index, .. } => {
                        self.select_right_panel_diff_file(*file_index, cx)
                    }
                }
                None
            }
            _ => return,
        };
        if let Some(target) = target {
            self.right_panel_diff_tree_cursor = Some(target);
            self.right_panel_diff_tree_list_state
                .scroll_to_reveal_item(target);
            cx.notify();
        }
        cx.stop_propagation();
    }
}
