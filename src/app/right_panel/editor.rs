use std::path::{Path, PathBuf};

use anyhow::Context as _;

use super::files::{AttachmentFile, RIGHT_PANEL_ICON_SIZE, file_menu_items};
use super::*;

pub(super) const MAX_ATTACHMENT_PREVIEW_BYTES: usize = 2 * 1024 * 1024;
const CSV_GUTTER_WIDTH: f32 = 48.0;
const CSV_HEADER_HEIGHT: f32 = 34.0;
const CSV_ROW_HEIGHT: f32 = 32.0;
/// Columns rendered on each side of the viewport, so a scroll step never
/// exposes an unbuilt cell before the next frame.
const CSV_COLUMN_OVERSCAN: usize = 1;

/// The language name for a file, as understood by [`crate::md::highlight`].
/// Names the lexer does not know simply render unhighlighted.
pub(super) fn file_highlighter_language(relative_path: &str) -> &'static str {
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

pub(in crate::app) fn is_svg_file(path: &str) -> bool {
    Path::new(path)
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("svg"))
}

pub(in crate::app) fn is_image_file(path: &str) -> bool {
    is_svg_file(path) || image::ImageFormat::from_path(path).is_ok()
}

/// GPUI's general ImageSource also admits UI callbacks, so it cannot cross
/// threads. These two in-memory variants can be safely returned by a worker.
#[derive(Clone)]
pub(in crate::app) enum FileImageSource {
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
pub(super) fn file_image_source(bytes: Vec<u8>, path: &str) -> anyhow::Result<FileImageSource> {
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

pub(super) struct LoadedRightPanelFile {
    pub(super) content: String,
    pub(super) writable: bool,
    pub(super) local_path: Option<PathBuf>,
    pub(super) image: Option<Result<FileImageSource, String>>,
    pub(super) pdf_path: Option<Result<PathBuf, String>>,
    pub(super) pdf_fingerprint: Option<(u64, Option<std::time::SystemTime>)>,
    pub(super) csv: Option<Result<Arc<super::super::artifacts::CsvTable>, String>>,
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

    pub(super) fn svg(content: String, local_path: Option<PathBuf>) -> Self {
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
        csv: Result<Arc<super::super::artifacts::CsvTable>, String>,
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
pub(in crate::app) fn read_workspace_image(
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
/// worker by [`RightPanel::read_right_panel_file_into_editor`], never from a frame.
fn read_right_panel_file(
    workspace: &raku_client::WorkspaceClient,
    project_path: &Path,
    relative_path: &str,
) -> LoadedRightPanelFile {
    if super::super::artifacts::is_pdf_file(relative_path) {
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
            super::super::artifacts::materialize_pdf_preview_cache(relative_path, &bytes)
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
            } else if super::super::artifacts::is_tabular_file(relative_path) {
                let table = Arc::new(super::super::artifacts::parse_csv(
                    &content,
                    super::super::artifacts::tabular_delimiter(relative_path),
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
            if super::super::artifacts::is_tabular_file(relative_path) {
                LoadedRightPanelFile::csv(message.clone(), false, None, Err(message))
            } else {
                LoadedRightPanelFile::text(message, false, None)
            }
        }
        Err(error) => {
            let message = tr!("files.unable_to_edit", error = error.to_string());
            if super::super::artifacts::is_tabular_file(relative_path) {
                LoadedRightPanelFile::csv(message.clone(), false, None, Err(message))
            } else {
                LoadedRightPanelFile::text(message, false, None)
            }
        }
    }
}

pub(super) fn read_attachment_file(
    attachment: &AttachmentFile,
    request: impl FnOnce(raku_client::Command) -> anyhow::Result<raku_client::ResponsePayload>,
) -> LoadedRightPanelFile {
    if super::super::artifacts::is_pdf_file(&attachment.name) {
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
            super::super::artifacts::materialize_pdf_preview_cache(
                &attachment.editor_path(),
                &bytes,
            )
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
            if super::super::artifacts::is_tabular_file(&attachment.name) {
                let table = Arc::new(super::super::artifacts::parse_csv(
                    &content,
                    super::super::artifacts::tabular_delimiter(&attachment.name),
                ));
                LoadedRightPanelFile::csv(content, false, None, Ok(table))
            } else {
                LoadedRightPanelFile::text(content, false, None)
            }
        }
        Err(error) => {
            let message = tr!("files.unable_to_open", error = error.to_string());
            if super::super::artifacts::is_tabular_file(&attachment.name) {
                LoadedRightPanelFile::csv(message.clone(), false, None, Err(message))
            } else {
                LoadedRightPanelFile::text(message, false, None)
            }
        }
    }
}

pub(super) fn attachment_text(bytes: Vec<u8>) -> anyhow::Result<String> {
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

pub(super) fn markdown_preview_menu_items(
    display_path: String,
    selected: String,
    can_side_chat: bool,
    selection: TranscriptSelection,
    raku: WeakEntity<Raku>,
) -> Vec<MenuItem> {
    let mut items = Vec::new();
    items.push(super::super::components::copy_text_menu_item(
        selected.clone(),
    ));
    items.push(MenuItem::Separator);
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

pub(super) fn csv_cell_menu_items(
    display_path: String,
    row_number: usize,
    cell_text: Option<String>,
    headers: &[String],
    row: &[String],
    can_side_chat: bool,
    raku: WeakEntity<Raku>,
) -> Vec<MenuItem> {
    let row_tsv = super::super::artifacts::format_csv_row_tsv(row);
    let row_markdown = super::super::artifacts::format_csv_row_markdown(headers, row);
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

/// Left edges of each CSV column relative to the end of the row-number gutter,
/// followed by the total width of all columns (`len == columns + 1`).
pub(super) fn csv_column_offsets(col_widths: &[f32]) -> Vec<f32> {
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
pub(super) fn csv_visible_columns(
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

pub(super) fn file_webview_id_if_active(
    display_path: &str,
    preview: bool,
    reading: bool,
    webview_loaded_epoch: u64,
    pdf_ready: bool,
    webview_id: Option<Uuid>,
) -> Option<Uuid> {
    let active = if super::super::artifacts::is_pdf_file(display_path) {
        pdf_ready
    } else if super::super::artifacts::is_html_file(display_path) {
        preview && !(reading && webview_loaded_epoch == 0)
    } else {
        false
    };
    active.then_some(webview_id).flatten()
}

pub(super) fn active_webview_id_for_state(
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
pub(super) enum MarkdownPreviewSource<'a> {
    Editor(&'a Entity<TextInput>),
    Text(&'a str),
}

/// The markdown preview cache key for a pasted text attachment. Prefixed so
/// it can never collide with a workspace-relative file path.
pub(super) fn pasted_text_preview_key(id: Uuid) -> String {
    format!("pasted-text:{id}")
}

/// Text selected in a pasted text attachment's rendered markdown, when that
/// attachment is the visible surface and is showing markdown rather than its
/// plain text.
pub(super) fn selected_pasted_text_preview_text<T: AsRef<str>>(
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

pub(super) fn selected_markdown_preview_text<T: AsRef<str>>(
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

impl RightPanel {
    pub(super) fn render_right_panel_file(
        &mut self,
        relative_path: String,
        attachment: Option<AttachmentFile>,
        pane_width: f32,
        host: &RightPanelHostContext,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = Theme::current(cx);
        let display_path = attachment
            .as_ref()
            .map(|attachment| attachment.name.to_string())
            .unwrap_or_else(|| relative_path.clone());
        let (editor_state, writable, _) = self.ensure_right_panel_file_editor(
            &relative_path,
            attachment.clone(),
            host,
            window,
            cx,
        );

        let is_markdown = file_highlighter_language(&display_path) == "markdown";
        let is_image = attachment.is_none() && is_image_file(&display_path);
        let is_svg = is_image && is_svg_file(&display_path);
        let is_pdf = super::super::artifacts::is_pdf_file(&display_path);
        let is_html = super::super::artifacts::is_html_file(&display_path);
        let is_tabular = super::super::artifacts::is_tabular_file(&display_path);
        let preview = if is_pdf {
            true
        } else if is_image || is_html || is_tabular {
            self.file_editors[&relative_path].preview
        } else {
            is_markdown && host.markdown_preview
        };
        let editor_snapshot = &self.file_editors[&relative_path];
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
            .and_then(|id| self.browsers.get(&id))
            .is_some_and(|browser| browser.read(cx).is_loading());
        let body = if initial_loading {
            self.render_empty_message(tr!("files.loading_file"), tr!("files.preparing_editor"), cx)
        } else if is_pdf {
            self.render_file_pdf_preview(&relative_path, window, cx)
        } else if is_html && preview && html_unavailable {
            let reason = self.file_editors[&relative_path].disk_content.clone();
            self.render_empty_message(tr!("files.preview_unavailable"), reason, cx)
        } else if is_html && preview {
            self.render_file_html_preview(
                &relative_path,
                attachment.as_ref(),
                host.workspace_path.as_deref(),
                window,
                cx,
            )
        } else if is_tabular && preview {
            self.render_file_csv_preview(
                &relative_path,
                &display_path,
                host.can_side_chat,
                window,
                cx,
            )
        } else if is_image && preview {
            self.render_file_image_preview(&relative_path, cx)
        } else if preview {
            self.render_file_markdown_preview(
                &relative_path,
                &display_path,
                MarkdownPreviewSource::Editor(&editor_state),
                host,
                cx,
            )
        } else {
            self.render_file_editor_body(
                &relative_path,
                &editor_state,
                pane_width,
                writable,
                host.code_font_size,
                window,
                cx,
            )
        };
        let reload_preview_button = show_reload_preview.then(|| {
            let focus = self.control_focus("file-preview-reload", cx);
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
                    this.reload_file_preview(&click_path, cx);
                }))
                .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                    if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                        this.reload_file_preview(&key_path, cx);
                        cx.stop_propagation();
                    }
                }))
        });
        let preview_toggle = (is_markdown || is_svg || is_html || is_tabular).then(|| {
            let focus = self.control_focus("file-preview-toggle", cx);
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
                    if let Some(host) = this.host_context(cx) {
                        this.toggle_file_preview(
                            &click_path,
                            host.selected_session,
                            host.markdown_preview,
                            cx,
                        );
                    }
                }))
                .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                    if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                        if let Some(host) = this.host_context(cx) {
                            this.toggle_file_preview(
                                &key_path,
                                host.selected_session,
                                host.markdown_preview,
                                cx,
                            );
                        }
                        cx.stop_propagation();
                    }
                }))
        });
        let attach_rel_path = attachment.is_none().then(|| relative_path.clone());
        let attach_weak = self.raku.clone();
        let file_actions = attachment
            .as_ref()
            .map(|attachment| attachment.path.clone())
            .or_else(|| {
                host.workspace_path
                    .as_deref()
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
        host: &RightPanelHostContext,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (Entity<TextInput>, bool, bool) {
        if let Some(editor) = self.file_editors.get(relative_path) {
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
        let raku = self.raku.clone();
        let state = cx.new(|cx| {
            let mut input = TextInput::new(window, cx)
                .multi_line()
                .syntax(Some(language))
                .code_editor()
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

        self.file_editors.insert(
            relative_path.to_owned(),
            RightPanelFileEditor {
                state: state.clone(),
                attachment,
                root: None,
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
                if let Some(editor) = this.file_editors.get_mut(subscribed_path.as_str()) {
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
            if matches!(event, InputEvent::Focus)
                && let Some(host) = this.host_context(cx)
            {
                this.reload_file_if_clean(focused_path.as_str(), &host, cx);
            }
        })
        .detach();

        self.read_right_panel_file_into_editor(relative_path.to_owned(), host, cx);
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
    fn read_right_panel_file_into_editor(
        &mut self,
        relative_path: String,
        host: &RightPanelHostContext,
        cx: &mut Context<Self>,
    ) {
        let attachment = self
            .file_editors
            .get(&relative_path)
            .and_then(|editor| editor.attachment.clone());
        let project_path = host.workspace_path.clone();
        let session_id = host.selected_session;
        if attachment.is_none() && (project_path.is_none() || session_id.is_none()) {
            // Nothing to read from. Say so in the editor rather than leaving it
            // looking like an empty file.
            if let Some(editor) = self.file_editors.get_mut(&relative_path) {
                editor.reading = false;
                editor.disk_content = tr!("files.no_project_is_open");
                editor.writable = false;
                // Previews with nothing to show report the reason on the same
                // "preview unavailable" card PDFs use, rather than sitting on
                // a loading placeholder or an empty native WebView. The
                // preview toggle is left as the user set it.
                editor.source_unavailable = true;
                if super::super::artifacts::is_tabular_file(&relative_path) {
                    editor.csv = Some(Err(editor.disk_content.clone()));
                }
                let state = editor.state.clone();
                let content = editor.disk_content.clone();
                state.update(cx, |state, cx| state.set_content(content, cx));
            }
            return;
        }
        let Some(editor) = self.file_editors.get_mut(&relative_path) else {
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

        cx.spawn(async move |panel, cx| {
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
            panel
                .update(cx, |panel, cx| {
                    let Some(host) = panel.host_context(cx) else {
                        return;
                    };
                    if host.selected_session != session_id
                        || !reading_attachment
                            && host.workspace_path.as_deref() != project_path.as_deref()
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
                    let Some(editor) = panel.file_editors.get_mut(&relative_path) else {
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
                    editor.root = project_path;
                    if deleted {
                        let effects = panel.close_deleted_right_panel_file(&relative_path, cx);
                        panel.emit_effects(effects, cx);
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
                    if editor.disk_content != content
                        || editor.local_path != local_path
                        || pdf_changed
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
                        panel.refresh_csv_visible_rows(session_id, &relative_path, cx);
                    }
                    cx.notify();
                })
                .ok();
        })
        .detach();
    }

    fn render_file_image_preview(&self, relative_path: &str, cx: &mut Context<Self>) -> Div {
        let theme = Theme::current(cx);
        let editor = &self.file_editors[relative_path];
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
            Some(Err(error)) => {
                self.render_empty_message(tr!("attachments.preview_unavailable"), error.clone(), cx)
            }
            None => self.render_empty_message(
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
    #[allow(clippy::too_many_arguments)]
    fn render_file_editor_body(
        &mut self,
        relative_path: &str,
        editor_state: &Entity<TextInput>,
        pane_width: f32,
        writable: bool,
        text_size: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        const GUTTER_PAD_LEFT: f32 = 16.0;
        const GUTTER_PAD_RIGHT: f32 = 22.0;
        const CONTENT_PAD_TOP: f32 = 10.0;
        const CONTENT_PAD_BOTTOM: f32 = 16.0;
        const CONTENT_PAD_RIGHT: f32 = 16.0;

        let line_height = (text_size * 1.5).round();

        // An open find bar follows whichever file this body is showing; a
        // cheap comparison every frame, one recompute on the frame after the
        // visible file actually changes.
        self.sync_file_search_target(relative_path, cx);
        let find_bar = self.render_file_search_bar(pane_width, writable, window, cx);

        let theme = Theme::current(cx);
        let code = crate::md::code_theme::CodeTheme::from_theme(&theme);
        let field = editor_state.read(cx);
        let line_count = field.line_count();
        let active_line = field.cursor_line();
        let heights = field.wrapped_line_heights();
        // A mono digit advances ~0.6em, so the gutter tracks the font size.
        let digit_width = (text_size * 0.6).ceil();
        let digits = line_count.to_string().len().max(2) as f32;
        let gutter_numbers_width = GUTTER_PAD_LEFT + digit_width * digits;
        let content_height = if heights.is_empty() {
            px(line_height) * line_count as f32
        } else {
            heights.iter().fold(Pixels::ZERO, |total, h| total + *h)
        };

        let viewport = self.editor_scroll_handle.clone();
        let number_color = code.line_number();
        let active_number_color = code.active_line_number();
        let code_family = crate::theme::Fonts::code_family(cx);
        let number_font = default_font(code_family.clone());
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
                            font: number_font.clone(),
                            color: if number - 1 == active_line {
                                active_number_color
                            } else {
                                number_color
                            },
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
        .w(px(gutter_numbers_width))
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
            .bg(code.background())
            .text_color(code.foreground())
            .font_family(code_family)
            .text_size(px(text_size))
            .line_height(px(line_height))
            .children(find_bar)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .relative()
                    .child(bounce(
                        &self.editor_scroll_handle,
                        &self.editor_scrollbar,
                        div()
                            .id(SharedString::from(format!("file-editor-{relative_path}")))
                            .size_full()
                            .overflow_y_scroll()
                            .track_scroll(&self.editor_scroll_handle)
                            .child(
                                div()
                                    .w_full()
                                    .pt(px(CONTENT_PAD_TOP))
                                    .pb(px(CONTENT_PAD_BOTTOM))
                                    .flex()
                                    .items_start()
                                    .child(gutter)
                                    .child(div().w(px(GUTTER_PAD_RIGHT)).flex_none())
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .pr(px(CONTENT_PAD_RIGHT))
                                            .child(editor_state.clone()),
                                    ),
                            ),
                    ))
                    .child(scrollbar::vertical(
                        &self.editor_scroll_handle,
                        &self.editor_scrollbar,
                    )),
            )
    }

    pub(in crate::app) fn toggle_file_preview(
        &mut self,
        relative_path: &str,
        session_id: Option<Uuid>,
        markdown_preview: bool,
        cx: &mut Context<Self>,
    ) {
        if is_svg_file(relative_path) {
            let Some(editor) = self.file_editors.get_mut(relative_path) else {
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
                let relative_path = relative_path.to_owned();
                cx.spawn(async move |panel, cx| {
                    let image = cx
                        .background_executor()
                        .spawn(async move {
                            file_image_source(content.into_bytes(), "preview.svg")
                                .map_err(|error| error.to_string())
                        })
                        .await;
                    let _ = panel.update(cx, |panel, cx| {
                        let current_session = panel
                            .host_context(cx)
                            .and_then(|host| host.selected_session);
                        if current_session != session_id {
                            return;
                        }
                        let Some(editor) = panel.file_editors.get_mut(&relative_path) else {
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
            .file_editors
            .get(relative_path)
            .and_then(|editor| editor.attachment.as_ref())
            .map(|attachment| attachment.name.to_string());
        let kind_path = display_name.as_deref().unwrap_or(relative_path);

        if super::super::artifacts::is_html_file(kind_path) {
            let Some(editor) = self.file_editors.get_mut(relative_path) else {
                return;
            };
            editor.preview = !editor.preview;
            if editor.preview {
                editor.preview_epoch = editor.preview_epoch.wrapping_add(1);
            }
            cx.notify();
            return;
        }

        if super::super::artifacts::is_tabular_file(kind_path) {
            let delimiter = super::super::artifacts::tabular_delimiter(kind_path);
            let Some(editor) = self.file_editors.get_mut(relative_path) else {
                return;
            };
            editor.preview = !editor.preview;
            if editor.preview && !editor.reading && editor.writable {
                let content = editor.state.read(cx).content().to_owned();
                let state_id = editor.state.entity_id();
                editor.parse_epoch = editor.parse_epoch.wrapping_add(1);
                let epoch = editor.parse_epoch;
                let relative_path = relative_path.to_owned();
                cx.spawn(async move |panel, cx| {
                    let table = cx
                        .background_executor()
                        .spawn(async move {
                            Arc::new(super::super::artifacts::parse_csv(&content, delimiter))
                        })
                        .await;
                    let _ = panel.update(cx, |panel, cx| {
                        let current_session = panel
                            .host_context(cx)
                            .and_then(|host| host.selected_session);
                        if current_session != session_id {
                            return;
                        }
                        let Some(editor) = panel.file_editors.get_mut(&relative_path) else {
                            return;
                        };
                        if editor.state.entity_id() != state_id || editor.parse_epoch != epoch {
                            return;
                        }
                        editor.csv = Some(Ok(table));
                        panel.refresh_csv_visible_rows(session_id, &relative_path, cx);
                        cx.notify();
                    });
                })
                .detach();
            }
            cx.notify();
            return;
        }

        self.toggle_markdown_preview(markdown_preview, cx);
    }

    fn reload_file_preview(&mut self, relative_path: &str, cx: &mut Context<Self>) {
        let should_reload_disk = {
            let Some(editor) = self.file_editors.get_mut(relative_path) else {
                return;
            };
            editor.preview_epoch = editor.preview_epoch.wrapping_add(1);
            editor.attachment.is_none() && !editor.dirty
        };
        if should_reload_disk && let Some(host) = self.host_context(cx) {
            self.read_right_panel_file_into_editor(relative_path.to_owned(), &host, cx);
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
            let editor = self.file_editors.get_mut(relative_path)?;
            *editor.webview_id.get_or_insert_with(Uuid::new_v4)
        };
        let browser = self.ensure_embedded_browser(webview_id, window, cx);
        let editor = self.file_editors.get(relative_path)?;
        Some((browser, editor.preview_epoch, editor.webview_loaded_epoch))
    }

    fn render_file_pdf_preview(
        &mut self,
        relative_path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let (pdf_path, reading, disk_content) = {
            let editor = &self.file_editors[relative_path];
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
                    if let Some(editor) = self.file_editors.get_mut(relative_path) {
                        editor.webview_loaded_epoch = preview_epoch;
                    }
                    let read_dir = path.parent().unwrap_or(path.as_path()).to_path_buf();
                    browser.update(cx, |view, cx| view.load_local_file(&path, &read_dir, cx));
                }
                div().flex_1().min_h_0().min_w_0().child(browser)
            }
            Some(Err(error)) => {
                self.render_empty_message(tr!("files.preview_unavailable"), error, cx)
            }
            None => self.render_empty_message(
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
        workspace: Option<&Path>,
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
                let editor = &self.file_editors[relative_path];
                (
                    editor.dirty,
                    editor.local_path.clone(),
                    editor.state.read(cx).content().to_owned(),
                )
            };
            if let Some(editor) = self.file_editors.get_mut(relative_path) {
                editor.webview_loaded_epoch = preview_epoch;
            }
            if !dirty
                && attachment.is_none()
                && let (Some(local_path), Some(workspace)) = (local_path, workspace)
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
        table: &super::super::artifacts::CsvTable,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .file_editors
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
                let session_id = this.host_context(cx).and_then(|host| host.selected_session);
                this.refresh_csv_visible_rows(session_id, &edited_path, cx);
            },
        )
        .detach();

        let grid_focus = cx.focus_handle();
        let row_count = table.rows.len();
        let list_state = ListState::new(row_count, gpui::ListAlignment::Top, px(32.0));
        list_state.reset_with_uniform_height(row_count, px(32.0));
        let view = super::super::artifacts::CsvTableViewState {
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
        // focus change alone does not re-render the cached right panel.
        cx.on_focus(&grid_focus, window, |_, _, cx| cx.notify())
            .detach();
        cx.on_blur(&grid_focus, window, |_, _, cx| cx.notify())
            .detach();
        if let Some(editor) = self.file_editors.get_mut(relative_path) {
            editor.csv_view = Some(view);
        }
    }

    fn toggle_csv_sort(&mut self, relative_path: &str, column: usize, cx: &mut Context<Self>) {
        let Some(editor) = self.file_editors.get_mut(relative_path) else {
            return;
        };
        let Some(view) = editor.csv_view.as_mut() else {
            return;
        };
        view.sort = match view.sort {
            Some((col, super::super::artifacts::CsvSortDirection::Asc)) if col == column => {
                Some((column, super::super::artifacts::CsvSortDirection::Desc))
            }
            Some((col, super::super::artifacts::CsvSortDirection::Desc)) if col == column => None,
            _ => Some((column, super::super::artifacts::CsvSortDirection::Asc)),
        };
        let session_id = self.host_context(cx).and_then(|host| host.selected_session);
        self.refresh_csv_visible_rows(session_id, relative_path, cx);
        cx.notify();
    }

    /// Recomputes the CSV preview's filtered and sorted row order on a worker.
    /// Until it lands the previous order stays on screen (clamped to the
    /// current table), and a pass superseded by a newer keystroke, sort, or
    /// table is dropped by its generation.
    fn refresh_csv_visible_rows(
        &mut self,
        session_id: Option<Uuid>,
        relative_path: &str,
        cx: &mut Context<Self>,
    ) {
        let Some(editor) = self.file_editors.get_mut(relative_path) else {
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
        cx.spawn(async move |panel, cx| {
            let rows =
                cx.background_executor()
                    .spawn({
                        let table = Arc::clone(&table);
                        async move {
                            super::super::artifacts::compute_visible_rows(&table, &query, sort)
                        }
                    })
                    .await;
            let _ = panel.update(cx, |panel, cx| {
                let current_session = panel
                    .host_context(cx)
                    .and_then(|host| host.selected_session);
                if current_session != session_id {
                    return;
                }
                let Some(editor) = panel.file_editors.get_mut(&relative_path) else {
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
        can_side_chat: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let csv = self.file_editors[relative_path].csv.clone();
        let table = match csv {
            Some(Ok(table)) => table,
            Some(Err(error)) => {
                return self.render_empty_message(tr!("files.preview_unavailable"), error, cx);
            }
            None => {
                return self.render_empty_message(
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
            let view = self.file_editors[relative_path]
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
                .child(self.render_empty_message(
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
                    .font_family(crate::theme::Fonts::code_family(cx))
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
            let focus = self.control_focus(format!("csv-header-{relative_path}-{col_index}"), cx);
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
                    .focus_ring(theme)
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
                                super::super::artifacts::CsvSortDirection::Asc => {
                                    "icons/chevron-up.svg"
                                }
                                super::super::artifacts::CsvSortDirection::Desc => {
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
                        .restrict_scroll_to_axis()
                        .track_scroll(&h_scroll)
                        .child(header_row),
                )
                .child(self.render_empty_message(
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
            let menu_panel = cx.entity().downgrade();
            let csv_menu =
                self.menu_handle_with("csv-preview-cell", cx, move |open, window, cx| {
                    if !open {
                        let _ = menu_panel.update(cx, |this, _| {
                            for editor in this.file_editors.values() {
                                if let Some(view) = editor.csv_view.as_ref() {
                                    view.context_cell.set(None);
                                }
                            }
                        });
                    }
                    let panel = menu_panel.clone();
                    window.defer(cx, move |_, cx| {
                        let _ = panel.update(cx, |_, cx| cx.notify());
                    });
                });
            let key_menu = csv_menu.clone();
            let key_path = relative_path.to_owned();
            let key_col_offsets = Rc::clone(&col_offsets);
            let menu_context_cell = context_cell.clone();
            let menu_table = Arc::clone(&table);
            let menu_display_path = display_path.to_owned();
            let menu_weak = self.raku.clone();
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
                    .child(bounce(
                        &list_state,
                        &v_scrollbar,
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
                    )),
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
                        // Otherwise GPUI turns a vertical wheel into a horizontal
                        // pan, so scrolling the rows would slide the columns.
                        .restrict_scroll_to_axis()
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
        let Some(editor) = self.file_editors.get_mut(relative_path) else {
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
        table: &Arc<super::super::artifacts::CsvTable>,
        visible_index: usize,
        total_width: f32,
        col_offsets: &[f32],
        columns: std::ops::Range<usize>,
        grid_focused: bool,
        context_cell: &Rc<std::cell::Cell<Option<(usize, Option<usize>)>>>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some((raw_row_index, cursor)) = self
            .file_editors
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
                    .font_family(crate::theme::Fonts::code_family(cx))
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
                    raw_row_index * super::super::artifacts::CSV_MAX_PREVIEW_COLS + col_index,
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
                    el.focus_outline(theme.focus_ring())
                })
                .cursor_default()
                .on_mouse_down(MouseButton::Right, move |_, _, _| {
                    cell_context_cell.set(Some((raw_row_index, Some(col_index))));
                })
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, window, cx| {
                        let Some(view) = this
                            .file_editors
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
    fn toggle_markdown_preview(&mut self, currently_enabled: bool, cx: &mut Context<Self>) {
        if currently_enabled {
            self.file_preview_selection.clear();
        }
        cx.emit(RightPanelEvent::ToggleMarkdownPreview);
        cx.notify();
    }

    /// The rendered-markdown alternative to the editor body, shown while the
    /// global preview toggle is on. It renders the editor's current text —
    /// unsaved edits included — with the transcript's markdown engine; the
    /// parse is cached per path, so re-rendering an unchanged document costs
    /// `Rc` clones, not a re-parse. Reads only in-memory editor state: the
    /// render path may not touch the filesystem.
    pub(super) fn render_file_markdown_preview(
        &mut self,
        relative_path: &str,
        display_path: &str,
        source: MarkdownPreviewSource<'_>,
        host: &RightPanelHostContext,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = Theme::current(cx);
        let fonts = crate::theme::Fonts::current(cx);
        let palette = MarkdownPalette::from_theme(&theme);
        let mut cache = self.file_preview_markdown.borrow_mut();
        if !matches!(cache.as_ref(), Some((cached, _)) if cached == relative_path) {
            *cache = Some((relative_path.to_owned(), MarkdownView::new()));
            self.file_preview_selection.clear();
        }
        let (_, view) = cache.as_mut().expect("entry ensured above");
        // Only a workspace file has a directory its images can be relative to.
        let directory = self
            .file_editors
            .get(relative_path)
            .filter(|editor| editor.attachment.is_none())
            .and_then(|_| Path::new(relative_path).parent())
            .map(Path::to_path_buf)
            .unwrap_or_default();
        match source {
            MarkdownPreviewSource::Editor(editor_state) => {
                view.set_text(editor_state.read(cx).content(), false);
            }
            MarkdownPreviewSource::Text(text) => view.set_text(text, false),
        }
        let panel_weak = cx.entity().downgrade();
        // Right panel is a cached entity, so opening or closing the preview
        // context menu needs a panel notify; a window refresh alone keeps the
        // cached card element in place after Copy or dismiss.
        let preview_menu = self.menu_handle_with("file-preview-math", cx, move |_, window, cx| {
            let panel = panel_weak.clone();
            window.defer(cx, move |_, cx| {
                let _ = panel.update(cx, |_, cx| cx.notify());
            });
        });
        // Typeset like an assistant reply in the transcript: same font, the
        // same size setting, and the same body metrics.
        let ctx = MarkdownCtx::new(
            format!("file-preview-{relative_path}"),
            &palette,
            host.transcript_markdown_metrics,
            self.file_preview_selection.clone(),
        )
        .with_font_family(fonts.transcript.clone())
        .with_code_font_family(fonts.code.clone())
        .with_font_fallbacks(fonts.fallbacks())
        .with_math_enabled(host.render_math)
        .with_context_menu(preview_menu.clone())
        .with_link_handler(host.markdown_link_handler.clone())
        .with_image_renderer(super::super::image_preview::document_image_renderer(
            self.raku.clone(),
            directory,
            host.workspace_path.clone(),
        ));
        let document = md::render::markdown(view, &ctx);

        let selection_input = {
            let selection = self.file_preview_selection.clone();
            let scroll =
                md::render::SelectionScroll::Handle(self.file_preview_scroll_handle.clone());
            canvas(
                |_, _, _| (),
                move |_, _, window, _| {
                    md::render::install_selection_input_with_scroll(
                        window,
                        &selection,
                        None,
                        Some(scroll.clone()),
                    )
                },
            )
            .absolute()
            .w(px(0.0))
            .h(px(0.0))
        };

        let menu_selection = self.file_preview_selection.clone();
        let menu_display_path = display_path.to_owned();
        let can_side_chat = host.can_side_chat;
        let menu_raku = self.raku.clone();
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
        let preview_menu_for_items = preview_menu.clone();
        let preview = context_menu(
            div().size_full().child(bounce(
                &self.file_preview_scroll_handle,
                &self.file_preview_scrollbar,
                scroll,
            )),
            SharedString::from(format!("file-preview-menu-{relative_path}")),
            &preview_menu,
            move |_| {
                if let Some(selected) = menu_selection.selection.borrow().selected_text() {
                    return markdown_preview_menu_items(
                        menu_display_path.clone(),
                        selected,
                        can_side_chat,
                        menu_selection.clone(),
                        menu_raku.clone(),
                    );
                }
                preview_menu_for_items
                    .context_position()
                    .map(|pos| {
                        super::super::components::unselected_text_menu_items(&menu_selection, pos)
                    })
                    .unwrap_or_default()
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
    fn reload_file_if_clean(
        &mut self,
        relative_path: &str,
        host: &RightPanelHostContext,
        cx: &mut Context<Self>,
    ) {
        if self
            .file_editors
            .get(relative_path)
            .is_none_or(|editor| editor.dirty)
        {
            return;
        }
        self.read_right_panel_file_into_editor(relative_path.to_owned(), host, cx);
    }

    pub(super) fn reload_clean_file_editors(
        &mut self,
        host: &RightPanelHostContext,
        cx: &mut Context<Self>,
    ) {
        // Uploaded attachments never change, so one successful read is final;
        // re-fetching them would re-download up to 32 MB per session switch.
        let paths = self
            .file_editors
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
            self.reload_file_if_clean(&path, host, cx);
        }
    }

    pub(super) fn save_visible_file(
        &mut self,
        host: &RightPanelHostContext,
        cx: &mut Context<Self>,
    ) -> RightPanelEffects {
        let mut effects = RightPanelEffects::default();
        let Some(relative_path) = self.visible_file_path() else {
            return effects;
        };
        let Some(workspace_path) = host.workspace_path.clone() else {
            return effects;
        };
        let Some(editor) = self.file_editors.get(&relative_path) else {
            return effects;
        };
        let root = editor
            .root
            .clone()
            .unwrap_or_else(|| workspace_path.clone());
        if !editor.writable {
            effects.toast = Some(if editor.reading {
                tr!("files.could_not_save_opening", path = relative_path)
            } else {
                tr!("files.could_not_save_read_only", path = relative_path)
            });
            cx.notify();
            return effects;
        }

        let content = editor.state.read(cx).content().to_owned();
        let Some(session_id) = host.selected_session else {
            return effects;
        };
        let epoch = if let Some(editor) = self.file_editors.get_mut(&relative_path) {
            editor.reading = false;
            editor.read_epoch += 1;
            editor.read_epoch
        } else {
            return effects;
        };
        let workspace = raku_client::WorkspaceClient::new(self.daemon.client());
        cx.spawn(async move |panel, cx| {
            let result = cx
                .background_executor()
                .spawn({
                    let root = root.clone();
                    let relative_path = relative_path.clone();
                    let content = content.clone();
                    async move {
                        match workspace.request(raku_client::WorkspaceOperation::WriteTextFile {
                            root,
                            relative_path: PathBuf::from(relative_path),
                            content,
                        })? {
                            raku_client::WorkspaceResult::Ack => Ok(()),
                            _ => anyhow::bail!("the daemon returned an invalid file response"),
                        }
                    }
                })
                .await;
            let _ = panel.update(cx, |panel, cx| {
                let Some(host) = panel.host_context(cx) else {
                    return;
                };
                if host.selected_session != Some(session_id)
                    || host
                        .workspace_path
                        .as_deref()
                        .is_none_or(|path| path != workspace_path)
                {
                    return;
                }
                match result {
                    Ok(()) => {
                        if let Some(editor) = panel.file_editors.get_mut(&relative_path)
                            && editor.read_epoch == epoch
                        {
                            let current = editor.state.read(cx).content();
                            editor.disk_content = content.clone();
                            editor.dirty = current != content;
                        }
                        // The edit is safe in the checkout it was made in. The
                        // panel shows the task's own checkout from here on.
                        if root != workspace_path {
                            panel.reload_file_if_clean(&relative_path, &host, cx);
                            panel.emit_effects(
                                RightPanelEffects {
                                    toast: Some(tr!(
                                        "files.saved_in_other_checkout",
                                        path = relative_path,
                                        folder = root.display()
                                    )),
                                    ..Default::default()
                                },
                                cx,
                            );
                        }
                    }
                    Err(error) => {
                        panel.emit_effects(
                            RightPanelEffects {
                                toast: Some(tr!(
                                    "files.could_not_save",
                                    path = relative_path,
                                    error = error.to_string()
                                )),
                                ..Default::default()
                            },
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
        effects
    }
}
