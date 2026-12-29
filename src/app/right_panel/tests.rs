use std::collections::{HashMap, HashSet};
use std::path::Path;

use super::diff::*;
use super::editor::*;
use super::files::*;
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
        let FileImageSource::Rendered(image) = file_image_source(bytes.into_inner(), path).unwrap()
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
        assert!(AttachmentFile::for_preview(Path::new(name), None, name, false, false).is_some());
    }
    for (name, is_dir, is_image) in [
        ("report.md", true, false),
        ("photo.png", false, true),
        ("archive.zip", false, false),
    ] {
        assert!(
            AttachmentFile::for_preview(Path::new(name), None, name, is_dir, is_image).is_none()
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
    let project_file = workspace.join("src/app/right_panel/mod.rs");
    let project_file_with_line = format!("{}:1596", project_file.display());
    let project_file_with_column = format!("{}:1596:8", project_file.display());
    let relative_project_file = Path::new("src")
        .join("app")
        .join("right_panel")
        .join("mod.rs")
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
    let positionless = crate::review_diff::from_file_changes(&[crate::model::ActivityFileChange {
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
        emphasis: Vec::new(),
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
    let source = include_str!("diff.rs");
    let start = source
        .find("\n    pub(super) fn render_right_panel_diff(")
        .expect("review render fn");
    let body = &source[start + 1..];
    let end = body
        .find("\n    fn review_diff_source_label(")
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
    let source = include_str!("diff.rs");
    let panel = source
        .split_once("\n    fn render_right_panel_diff_line(")
        .expect("review diff line renderer")
        .1
        .split_once("\n    #[allow(clippy::too_many_arguments)]")
        .expect("review diff line renderer end")
        .0;
    let shared = source
        .split_once("\npub(in crate::app) fn render_diff_code_row(")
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
    let source = include_str!("files.rs");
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
             walk the tree in refresh_working_tree instead"
        );
    }
}

/// Same guard for the file editor, which `render_right_panel_file` reaches
/// on every frame that draws a file tab. Opening a large file used to read
/// it inline, so the frame that revealed the tab paid for the whole file.
#[test]
fn the_file_editor_render_path_does_no_filesystem_work() {
    let source = include_str!("editor.rs");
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
    let rows = filtered_working_tree_entries(root, &files, " SRC/ ", &collapsed);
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
    let source = include_str!("mod.rs");
    let header = source
        .split_once("\n    fn render_right_panel_header(")
        .expect("right panel header renderer")
        .1
        .split_once("\nimpl Render for RightPanel")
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
        selected_markdown_preview_text(true, true, Some(&file_surface), None, &selection, |_| {
            false
        }),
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
        selected_markdown_preview_text(false, true, Some(&file_surface), None, &selection, |_| {
            false
        }),
        None
    );
    assert_eq!(
        selected_markdown_preview_text(true, false, Some(&file_surface), None, &selection, |_| {
            false
        }),
        None
    );
    assert_eq!(
        selected_markdown_preview_text(true, true, Some(&diff_surface), None, &selection, |_| {
            false
        }),
        None
    );
    assert_eq!(
        selected_markdown_preview_text(true, true, Some(&code_surface), None, &selection, |_| {
            false
        }),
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
        Ctx as MarkdownCtx, MarkdownView, Metrics as MarkdownMetrics, Palette as MarkdownPalette,
        frame_reset, install_selection_input, markdown,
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
        Ctx as MarkdownCtx, MarkdownView, Metrics as MarkdownMetrics, Palette as MarkdownPalette,
        frame_reset, install_selection_input, markdown,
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
                    let Some(selected) = menu_selection.selection.borrow().selected_text() else {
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
        Ctx as MarkdownCtx, MarkdownView, Metrics as MarkdownMetrics, Palette as MarkdownPalette,
        frame_reset, install_selection_input, markdown,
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
                    let Some(selected) = menu_selection.selection.borrow().selected_text() else {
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
        active_webview_id_for_state(true, false, Some(&diff_surface), None, |_, _| Some(html_id)),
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
        v_scrollbar: Rc<ScrollbarState>,
        h_scroll: ScrollHandle,
    }

    impl Render for CsvScrollHarness {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let total_width = 900.0;
            div().w(px(400.0)).h(px(500.0)).flex().flex_col().child(
                div()
                    .id("csv-h-scroll-test")
                    .flex_1()
                    .min_h_0()
                    .overflow_x_scroll()
                    .restrict_scroll_to_axis()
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
                                div().flex_1().min_h_0().w_full().child(bounce(
                                    &self.list_state,
                                    &self.v_scrollbar,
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
                                )),
                            ),
                    ),
            )
        }
    }

    let list_state = ListState::new(100, gpui::ListAlignment::Top, px(32.0));
    list_state.reset_with_uniform_height(100, px(32.0));
    let (harness, cx) = cx.add_window_view(|_, _| CsvScrollHarness {
        list_state: list_state.clone(),
        v_scrollbar: ScrollbarState::new(),
        h_scroll: ScrollHandle::new(),
    });
    cx.run_until_parked();

    let first_row = cx.debug_bounds("csv-row-0").expect("first csv row bounds");
    assert_eq!(first_row.size.height, px(32.0));

    // Scroll vertically inside the horizontally-scrollable table wrapper.
    let target = point(px(100.0), first_row.center().y);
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

    // Only a horizontal gesture pans the columns.
    let panned = |cx: &mut gpui::VisualTestContext| {
        cx.read_entity(&harness, |view, _| view.h_scroll.offset().x)
    };
    assert_eq!(panned(cx), px(0.0));
    cx.simulate_event(gpui::ScrollWheelEvent {
        position: target,
        delta: gpui::ScrollDelta::Pixels(point(px(-50.0), px(0.0))),
        touch_phase: gpui::TouchPhase::Started,
        ..Default::default()
    });
    assert_eq!(panned(cx), px(-50.0));

    // Pulling past the top bounces the rows and leaves the header in place.
    harness.update(cx, |view, cx| {
        view.list_state.scroll_to(gpui::ListOffset::default());
        cx.notify();
    });
    cx.run_until_parked();
    for (touch_phase, delta) in [
        (gpui::TouchPhase::Started, 0.0),
        (gpui::TouchPhase::Moved, 120.0),
    ] {
        cx.simulate_event(gpui::ScrollWheelEvent {
            position: target,
            delta: gpui::ScrollDelta::Pixels(point(px(0.0), px(delta))),
            touch_phase,
            ..Default::default()
        });
    }
    let stretched = cx.debug_bounds("csv-row-0").expect("first csv row bounds");
    assert!(stretched.top() > first_row.top());
}

fn baseline_root_snapshot() -> RightPanelRootSnapshot {
    RightPanelRootSnapshot {
        theme_is_dark: true,
        fonts_generation: 0,
        language: raku_protocol::i18n::AppLanguage::English,
        code_font_size_bits: 13.0f32.to_bits(),
        transcript_font_size: raku_client::persistence::TranscriptFontSize::Medium,
        render_math: true,
        markdown_preview: true,
        selected_session: None,
        has_selected_project: false,
        workspace_path_hash: 0,
        latest_review_turn: None,
        side_chat_tabs_hash: 0,
        can_side_chat: false,
        images_revision: 0,
    }
}

#[test]
fn right_panel_effects_track_empty_state_and_merge() {
    let mut effects = RightPanelEffects::default();
    assert!(effects.is_empty());

    effects.merge(RightPanelEffects {
        visible: Some(true),
        widen_for_file_editor: Some(220.0f32.to_bits()),
        widen_for_review: false,
        toast: None,
        refresh_composer_sources: false,
        notify_transcript_pane: false,
        surfaces_changed: false,
        closed_surfaces: Vec::new(),
    });
    assert!(!effects.is_empty());

    let closed_id = Uuid::new_v4();
    effects.merge(RightPanelEffects {
        visible: Some(false),
        widen_for_file_editor: None,
        widen_for_review: true,
        toast: Some("saved".to_owned()),
        refresh_composer_sources: true,
        notify_transcript_pane: true,
        surfaces_changed: true,
        closed_surfaces: vec![closed_id],
    });
    assert_eq!(
        effects,
        RightPanelEffects {
            visible: Some(false),
            widen_for_file_editor: Some(220.0f32.to_bits()),
            widen_for_review: true,
            toast: Some("saved".to_owned()),
            refresh_composer_sources: true,
            notify_transcript_pane: true,
            surfaces_changed: true,
            closed_surfaces: vec![closed_id],
        }
    );

    let only_transcript = RightPanelEffects {
        notify_transcript_pane: true,
        ..Default::default()
    };
    assert!(!only_transcript.is_empty());
}

#[test]
fn should_notify_from_root_change_gates_streaming_and_allows_relevant_updates() {
    let base = baseline_root_snapshot();
    let files = Some(RightPanelSurface::Files);
    let diff = Some(RightPanelSurface::Diff);
    let terminal = Some(RightPanelSurface::Terminal(Uuid::new_v4()));
    let browser = Some(RightPanelSurface::Browser(Uuid::new_v4()));
    let context = Some(RightPanelSurface::Context);
    let background = Some(RightPanelSurface::BackgroundWork {
        key: BackgroundWorkKey::new(BackgroundWorkKind::Process, "bg-1"),
        title: "Build".to_owned(),
    });
    let side_chat = Some(RightPanelSurface::SideChat {
        id: Uuid::new_v4(),
        title: "Side".into(),
    });

    // Self-contained surfaces skip unchanged snapshots (streaming commits).
    for surface in [&files, &diff, &terminal, &browser] {
        assert!(!should_notify_from_root_change(
            false,
            true,
            surface.as_ref(),
            Some(&base),
            &base,
        ));
    }

    // Panel slide suppresses fan-out even if snapshots differ or surface is root-hosted.
    let mut changed = base.clone();
    changed.theme_is_dark = false;
    assert!(!should_notify_from_root_change(
        true,
        true,
        context.as_ref(),
        Some(&base),
        &changed,
    ));

    // Any field change in RightPanelRootSnapshot invalidates self-contained panels.
    let mutations: [fn(&mut RightPanelRootSnapshot); 14] = [
        |s| s.theme_is_dark = false,
        |s| s.fonts_generation = 1,
        |s| s.language = raku_protocol::i18n::AppLanguage::SimplifiedChinese,
        |s| s.code_font_size_bits = 14.0f32.to_bits(),
        |s| s.transcript_font_size = raku_client::persistence::TranscriptFontSize::Large,
        |s| s.render_math = false,
        |s| s.markdown_preview = false,
        |s| s.selected_session = Some(Uuid::nil()),
        |s| s.has_selected_project = true,
        |s| s.workspace_path_hash = 42,
        |s| s.latest_review_turn = Some(ReviewDiffSource::Uncommitted),
        |s| s.side_chat_tabs_hash = 99,
        |s| s.can_side_chat = true,
        |s| s.images_revision = 1,
    ];
    for mutate in mutations {
        let mut next = base.clone();
        mutate(&mut next);
        assert!(should_notify_from_root_change(
            false,
            true,
            files.as_ref(),
            Some(&base),
            &next,
        ));
    }

    // Root-hosted surfaces invalidate on root changes while visible, not while hidden.
    for surface in [&context, &background, &side_chat] {
        assert!(should_notify_from_root_change(
            false,
            true,
            surface.as_ref(),
            Some(&base),
            &base,
        ));
        assert!(!should_notify_from_root_change(
            false,
            false,
            surface.as_ref(),
            Some(&base),
            &base,
        ));
    }
}

struct IsolationRootHost {
    snapshot: RightPanelRootSnapshot,
    right_panel_visible: bool,
    streaming_tick: usize,
    sibling_pane: Entity<IsolationSiblingPane>,
    right_panel: Entity<IsolationRightPanelPane>,
}

struct IsolationSiblingPane {
    renders: std::cell::Cell<usize>,
}

struct IsolationRightPanelPane {
    active_surface: RightPanelSurface,
    last_snapshot: Option<RightPanelRootSnapshot>,
    panel_revision: usize,
    renders: std::cell::Cell<usize>,
}

impl Render for IsolationSiblingPane {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        self.renders.set(self.renders.get() + 1);
        div().size_full().child("sibling")
    }
}

impl Render for IsolationRightPanelPane {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        self.renders.set(self.renders.get() + 1);
        div()
            .size_full()
            .child(format!("right-panel-{}", self.panel_revision))
    }
}

impl Render for IsolationRootHost {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let _ = self.streaming_tick;
        div()
            .size_full()
            .flex()
            .child(
                self.sibling_pane
                    .clone()
                    .cached(gpui::StyleRefinement::default().w(px(300.0)).h_full()),
            )
            .child(
                self.right_panel
                    .clone()
                    .cached(gpui::StyleRefinement::default().w(px(320.0)).h_full()),
            )
    }
}

fn spawn_isolation_window(
    cx: &mut gpui::TestAppContext,
) -> (Entity<IsolationRootHost>, &mut gpui::VisualTestContext) {
    let (harness, cx) = cx.add_window_view(|_, cx| {
        let snapshot = baseline_root_snapshot();
        let sibling_pane = cx.new(|_| IsolationSiblingPane {
            renders: std::cell::Cell::new(0),
        });
        let right_panel = cx.new(|_| IsolationRightPanelPane {
            active_surface: RightPanelSurface::Files,
            last_snapshot: Some(snapshot.clone()),
            panel_revision: 0,
            renders: std::cell::Cell::new(0),
        });
        let root: Entity<IsolationRootHost> = cx.entity();
        sibling_pane.update(cx, |_, cx| {
            cx.observe(&root, |_, _, cx| cx.notify()).detach();
        });
        right_panel.update(cx, |_, cx| {
            cx.observe(&root, |this, root, cx| {
                let root = root.read(cx);
                let notify = should_notify_from_root_change(
                    false,
                    root.right_panel_visible,
                    Some(&this.active_surface),
                    this.last_snapshot.as_ref(),
                    &root.snapshot,
                );
                this.last_snapshot = Some(root.snapshot.clone());
                if notify {
                    cx.notify();
                }
            })
            .detach();
        });
        IsolationRootHost {
            snapshot,
            right_panel_visible: true,
            streaming_tick: 0,
            sibling_pane,
            right_panel,
        }
    });
    cx.run_until_parked();
    (harness, cx)
}

#[gpui::test]
fn independent_right_panel_notify_replays_cached_sibling_pane(cx: &mut gpui::TestAppContext) {
    let (harness, cx) = spawn_isolation_window(cx);
    let (sibling_pane, right_panel) = cx.read_entity(&harness, |host, _| {
        (host.sibling_pane.clone(), host.right_panel.clone())
    });
    assert_eq!(sibling_pane.read_with(cx, |p, _| p.renders.get()), 1);
    assert_eq!(right_panel.read_with(cx, |p, _| p.renders.get()), 1);

    // Internal right-panel updates only rebuild the right panel; the cached
    // sibling pane replays without re-rendering.
    right_panel.update(cx, |panel, cx| {
        panel.panel_revision += 1;
        cx.notify();
    });
    cx.run_until_parked();

    assert_eq!(right_panel.read_with(cx, |p, _| p.renders.get()), 2);
    assert_eq!(sibling_pane.read_with(cx, |p, _| p.renders.get()), 1);

    // Targeted sibling invalidation (mirroring `notify_transcript_pane`) does
    // not rebuild the right panel.
    sibling_pane.update(cx, |_, cx| cx.notify());
    cx.run_until_parked();

    assert_eq!(sibling_pane.read_with(cx, |p, _| p.renders.get()), 2);
    assert_eq!(right_panel.read_with(cx, |p, _| p.renders.get()), 2);
}

#[gpui::test]
fn root_streaming_notify_skips_cached_right_panel_until_snapshot_or_root_hosted_surface(
    cx: &mut gpui::TestAppContext,
) {
    let (harness, cx) = spawn_isolation_window(cx);
    let (sibling_pane, right_panel) = cx.read_entity(&harness, |host, _| {
        (host.sibling_pane.clone(), host.right_panel.clone())
    });
    assert_eq!(sibling_pane.read_with(cx, |p, _| p.renders.get()), 1);
    assert_eq!(right_panel.read_with(cx, |p, _| p.renders.get()), 1);

    // Unrelated root notify (streaming commit): sibling rebuilds, self-contained right panel skips.
    harness.update(cx, |root, cx| {
        root.streaming_tick += 1;
        cx.notify();
    });
    cx.run_until_parked();

    assert_eq!(sibling_pane.read_with(cx, |p, _| p.renders.get()), 2);
    assert_eq!(right_panel.read_with(cx, |p, _| p.renders.get()), 1);

    // Root snapshot change (theme, fonts generation, session switch, etc.) rebuilds right panel.
    harness.update(cx, |root, cx| {
        root.snapshot.fonts_generation += 1;
        cx.notify();
    });
    cx.run_until_parked();

    assert_eq!(sibling_pane.read_with(cx, |p, _| p.renders.get()), 3);
    assert_eq!(right_panel.read_with(cx, |p, _| p.renders.get()), 2);

    // Switching to a root-hosted surface lets subsequent root notifies reach it.
    right_panel.update(cx, |panel, cx| {
        panel.active_surface = RightPanelSurface::Context;
        cx.notify();
    });
    cx.run_until_parked();
    assert_eq!(right_panel.read_with(cx, |p, _| p.renders.get()), 3);

    harness.update(cx, |root, cx| {
        root.streaming_tick += 1;
        cx.notify();
    });
    cx.run_until_parked();
    assert_eq!(right_panel.read_with(cx, |p, _| p.renders.get()), 4);
}

#[test]
fn tab_strip_keys_navigate_close_and_consume_boundaries() {
    assert_eq!(
        tab_strip_key_action("left", 0, 3),
        Some(TabStripKeyAction::Consume)
    );
    assert_eq!(
        tab_strip_key_action("left", 2, 3),
        Some(TabStripKeyAction::Focus(1))
    );
    assert_eq!(
        tab_strip_key_action("right", 2, 3),
        Some(TabStripKeyAction::Consume)
    );
    assert_eq!(
        tab_strip_key_action("right", 0, 3),
        Some(TabStripKeyAction::Focus(1))
    );
    assert_eq!(
        tab_strip_key_action("home", 2, 3),
        Some(TabStripKeyAction::Focus(0))
    );
    assert_eq!(
        tab_strip_key_action("end", 0, 3),
        Some(TabStripKeyAction::Focus(2))
    );
    assert_eq!(
        tab_strip_key_action("backspace", 1, 3),
        Some(TabStripKeyAction::Close(1))
    );
    assert_eq!(
        tab_strip_key_action("delete", 1, 3),
        Some(TabStripKeyAction::Close(1))
    );
    assert_eq!(tab_strip_key_action("enter", 1, 3), None);
    assert_eq!(tab_strip_key_action("left", 0, 0), None);
}

#[test]
fn browser_and_terminal_tabs_are_distinct_surfaces_with_expected_icons() {
    let b1 = RightPanelSurface::new_browser();
    let b2 = RightPanelSurface::new_browser();
    let t1 = RightPanelSurface::new_terminal();
    let t2 = RightPanelSurface::new_terminal();
    assert_ne!(b1, b2);
    assert_ne!(t1, t2);
    let surfaces = vec![b1.clone(), t1.clone()];
    assert_eq!(reusable_surface_index(&surfaces, &b2), None);
    assert_eq!(reusable_surface_index(&surfaces, &t2), None);
    assert_eq!(right_panel_tab_icon(&b1, None), "icons/globe.svg");
    assert_eq!(right_panel_tab_icon(&t1, None), "icons/terminal.svg");
}

#[test]
fn detach_agent_terminals_leaves_tabs_intact_under_user_control() {
    let removed_caller = Uuid::new_v4();
    let other_caller = Uuid::new_v4();
    let term_removed = Uuid::new_v4();
    let term_other = Uuid::new_v4();
    let browser_removed = Uuid::new_v4();

    let surfaces = vec![
        RightPanelSurface::Terminal(term_removed),
        RightPanelSurface::Terminal(term_other),
        RightPanelSurface::Browser(browser_removed),
    ];
    let mut meta = HashMap::from([
        (
            term_removed,
            host_tools::SurfaceMetadata::agent(removed_caller),
        ),
        (term_other, host_tools::SurfaceMetadata::agent(other_caller)),
        (
            browser_removed,
            host_tools::SurfaceMetadata::agent(removed_caller),
        ),
    ]);

    assert!(detach_agent_terminals_in(
        &surfaces,
        &mut meta,
        removed_caller
    ));
    // Terminal stays in surfaces list, converted to user-owned with no grants.
    assert_eq!(surfaces.len(), 3);
    assert!(!meta[&term_removed].is_agent_owned());
    assert_eq!(
        meta[&term_removed].active_grants_count(std::time::Instant::now()),
        0
    );
    // Other caller's terminal and browser tab are untouched by terminal detachment.
    assert!(meta[&term_other].is_agent_owned());
    assert!(meta[&browser_removed].is_agent_owned());
    // Second pass is a no-op.
    assert!(!detach_agent_terminals_in(
        &surfaces,
        &mut meta,
        removed_caller
    ));
}

#[test]
fn is_right_panel_menu_id_matches_only_right_panel_menus() {
    assert!(is_right_panel_menu_id("add-right-panel-surface"));
    assert!(is_right_panel_menu_id("right-panel-tab-share-123"));

    assert!(!is_right_panel_menu_id("share-right-panel-surface"));
    assert!(!is_right_panel_menu_id("side-chats"));
    assert!(!is_right_panel_menu_id("environment-summary"));
    assert!(!is_right_panel_menu_id("model-picker"));
    assert!(!is_right_panel_menu_id("project-123"));
}

#[test]
fn vertical_focus_step_handles_boundaries_and_empty_groups() {
    assert_eq!(vertical_focus_step("down", Some(0), 4), Some(1));
    assert_eq!(vertical_focus_step("down", Some(3), 4), Some(3));
    assert_eq!(vertical_focus_step("up", Some(2), 4), Some(1));
    assert_eq!(vertical_focus_step("up", Some(0), 4), Some(0));
    assert_eq!(vertical_focus_step("home", Some(2), 4), Some(0));
    assert_eq!(vertical_focus_step("end", Some(1), 4), Some(3));
    assert_eq!(vertical_focus_step("down", None, 4), Some(0));
    assert_eq!(vertical_focus_step("up", None, 4), Some(3));
    assert_eq!(vertical_focus_step("enter", Some(1), 4), None);
    assert_eq!(vertical_focus_step("down", Some(0), 0), None);
}

#[test]
fn focus_existing_surface_target_preserves_active_matching_tab() {
    let b1 = RightPanelSurface::new_browser();
    let b2 = RightPanelSurface::new_browser();
    let t1 = RightPanelSurface::new_terminal();
    let t2 = RightPanelSurface::new_terminal();
    let surfaces = vec![b1, b2, t1, t2];

    assert_eq!(
        focus_existing_surface_target(&surfaces, Some(1), |s| s.browser_id().is_some()),
        FocusSurfaceTarget::KeepActive
    );
    assert_eq!(
        focus_existing_surface_target(&surfaces, Some(2), |s| s.browser_id().is_some()),
        FocusSurfaceTarget::ActivateTab(0)
    );
    assert_eq!(
        focus_existing_surface_target(&surfaces, Some(3), |s| s.terminal_id().is_some()),
        FocusSurfaceTarget::KeepActive
    );
    assert_eq!(
        focus_existing_surface_target(&surfaces, Some(0), |s| s.terminal_id().is_some()),
        FocusSurfaceTarget::ActivateTab(2)
    );
    assert_eq!(
        focus_existing_surface_target(&[], None, |s| s.browser_id().is_some()),
        FocusSurfaceTarget::OpenNew
    );
}

#[gpui::test]
fn add_tab_button_sits_next_to_tabs_and_stays_visible_on_overflow(cx: &mut gpui::TestAppContext) {
    struct TabHeaderHarness {
        header_width: f32,
        tab_count: usize,
        scroll_handle: ScrollHandle,
    }

    impl Render for TabHeaderHarness {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let mut tabs = div()
                .id("test-right-panel-tabs")
                .h_full()
                .min_w_0()
                .flex_shrink(1.0)
                .flex()
                .items_center()
                .gap(px(4.0))
                .overflow_x_scroll()
                .track_scroll(&self.scroll_handle);
            for index in 0..self.tab_count {
                tabs = tabs.child(
                    div()
                        .id(SharedString::from(format!("test-right-panel-tab-{index}")))
                        .debug_selector(move || format!("test-right-panel-tab-{index}"))
                        .h(px(28.0))
                        .min_w(px(100.0))
                        .max_w(px(176.0))
                        .flex_none()
                        .child(format!("Tab {index}")),
                );
            }
            let tabs_viewport = div()
                .relative()
                .h_full()
                .min_w_0()
                .flex_shrink(1.0)
                .overflow_hidden()
                .flex()
                .child(tabs);
            let add_button = div()
                .id("test-add-tab-button")
                .debug_selector(|| "test-add-tab-button".to_owned())
                .size(px(28.0))
                .flex_none();

            div()
                .w(px(self.header_width))
                .h(px(48.0))
                .debug_selector(|| "test-right-panel-header".to_owned())
                .flex()
                .items_center()
                .pl(px(10.0))
                .pr(px(RIGHT_WINDOW_NAVIGATION_WIDTH + RIGHT_TITLEBAR_GAP))
                .child(
                    div()
                        .h_full()
                        .min_w_0()
                        .flex_1()
                        .flex()
                        .items_center()
                        .gap(px(4.0))
                        .child(tabs_viewport)
                        .child(add_button),
                )
        }
    }

    let scroll_handle = ScrollHandle::new();
    let (harness, cx) = cx.add_window_view(|_, _| TabHeaderHarness {
        header_width: 460.0,
        tab_count: 1,
        scroll_handle: scroll_handle.clone(),
    });
    cx.run_until_parked();

    let tab_0 = cx
        .debug_bounds("test-right-panel-tab-0")
        .expect("single tab bounds");
    let add_button = cx
        .debug_bounds("test-add-tab-button")
        .expect("add button bounds with single tab");
    assert!(
        tab_0.size.width >= px(100.0),
        "single tab should keep its min width: {tab_0:?}"
    );
    assert!(
        add_button.left() - tab_0.right() <= px(8.0),
        "plus button should sit right next to tab: tab={tab_0:?}, add={add_button:?}"
    );

    harness.update(cx, |view, cx| {
        view.header_width = 300.0;
        view.tab_count = 6;
        cx.notify();
    });
    cx.run_until_parked();

    let header_bounds = cx
        .debug_bounds("test-right-panel-header")
        .expect("overflow header bounds");
    let overflow_add_button = cx
        .debug_bounds("test-add-tab-button")
        .expect("add button bounds on overflow");
    let max_offset = cx.read_entity(&harness, |view, _| view.scroll_handle.max_offset().x);
    assert!(
        max_offset > px(0.0),
        "overflowing tabs should scroll horizontally: max_offset={max_offset:?}"
    );
    assert!(
        overflow_add_button.right() <= header_bounds.right(),
        "plus button should stay inside header on overflow: header={header_bounds:?}, add={overflow_add_button:?}"
    );
}

#[test]
fn sharing_a_simulator_covers_only_the_device_the_menu_showed() {
    let device = |name: &str| Some(name.to_owned());
    assert_eq!(device_to_share(device("a"), device("a")), device("a"));
    assert_eq!(device_to_share(device("b"), device("a")), None);
    assert_eq!(device_to_share(device("a"), None), None);
    assert_eq!(device_to_share(None, device("a")), None);
    assert_eq!(device_to_share(None, None), None);

    let session_id = Uuid::new_v4();
    let items = RightPanel::build_surface_share_menu_items(
        WeakEntity::new_invalid(),
        Uuid::new_v4(),
        host_tools::PanelSurfaceKind::Simulator,
        None,
        "iPhone".into(),
        device("6162ACDB-43F0-4854-B7C8-9BCE3FC18A61"),
        false,
        &ShareContextSnapshot {
            session_id: Some(session_id),
            is_eligible: true,
            ..Default::default()
        },
        std::time::Instant::now(),
    );
    assert!(
        !items.iter().any(|item| matches!(
            item,
            MenuItem::Header(text) if text.contains("6162ACDB")
        )),
        "the menu should not show a device identifier"
    );
}

#[test]
fn surface_share_menu_items_omit_durations_and_reflect_grant_state() {
    let surface_id = Uuid::new_v4();
    let session_id = Uuid::new_v4();
    let caller_id = Uuid::new_v4();
    let now = std::time::Instant::now();

    let ineligible_ctx = ShareContextSnapshot::default();
    assert!(
        RightPanel::build_surface_share_menu_items(
            WeakEntity::new_invalid(),
            surface_id,
            host_tools::PanelSurfaceKind::Terminal,
            None,
            "Terminal".into(),
            None,
            false,
            &ineligible_ctx,
            now,
        )
        .is_empty(),
        "ineligible user-owned surface should not produce menu items"
    );

    let eligible_ctx = ShareContextSnapshot {
        session_id: Some(session_id),
        is_eligible: true,
        is_group: false,
        group_members: Vec::new(),
        caller_names: HashMap::new(),
    };

    let unshared = RightPanel::build_surface_share_menu_items(
        WeakEntity::new_invalid(),
        surface_id,
        host_tools::PanelSurfaceKind::Terminal,
        None,
        "Terminal".into(),
        None,
        false,
        &eligible_ctx,
        now,
    );
    assert_eq!(unshared.len(), 3);
    assert!(
        matches!(&unshared[0], MenuItem::Header(text) if text.as_ref() == tr!("right_panel.share_menu_title"))
    );
    assert!(matches!(
        &unshared[1],
        MenuItem::Entry {
            label,
            selected: false,
            disabled: false,
            destructive: false,
            ..
        } if label.as_ref() == tr!("right_panel.share_with_task")
    ));
    assert!(matches!(
        &unshared[2],
        MenuItem::Entry {
            label,
            selected: false,
            disabled: false,
            destructive: false,
            ..
        } if label.as_ref() == tr!("right_panel.share_allow_control")
    ));

    let mut read_meta = host_tools::SurfaceMetadata::user();
    read_meta.grant_for_caller(session_id, host_tools::AttachGrant::Read, None, None);
    let read_shared = RightPanel::build_surface_share_menu_items(
        WeakEntity::new_invalid(),
        surface_id,
        host_tools::PanelSurfaceKind::Terminal,
        Some(&read_meta),
        "Terminal".into(),
        None,
        false,
        &eligible_ctx,
        now,
    );
    assert_eq!(read_shared.len(), 5);
    assert!(matches!(
        &read_shared[1],
        MenuItem::Entry {
            label,
            selected: true,
            ..
        } if label.as_ref() == tr!("right_panel.share_with_task")
    ));
    assert!(matches!(
        &read_shared[2],
        MenuItem::Entry {
            label,
            selected: false,
            ..
        } if label.as_ref() == tr!("right_panel.share_allow_control")
    ));
    assert!(matches!(read_shared[3], MenuItem::Separator));
    assert!(matches!(
        &read_shared[4],
        MenuItem::Entry {
            label,
            destructive: true,
            ..
        } if label.as_ref() == tr!("right_panel.share_stop")
    ));

    let mut control_meta = host_tools::SurfaceMetadata::user();
    control_meta.grant_for_caller(
        session_id,
        host_tools::AttachGrant::Control,
        Some("https://example.com".into()),
        None,
    );
    let control_shared = RightPanel::build_surface_share_menu_items(
        WeakEntity::new_invalid(),
        surface_id,
        host_tools::PanelSurfaceKind::Browser,
        Some(&control_meta),
        "Example".into(),
        Some("https://example.com".into()),
        false,
        &eligible_ctx,
        now,
    );
    assert_eq!(control_shared.len(), 6);
    assert!(
        matches!(&control_shared[0], MenuItem::Header(text) if text.as_ref() == tr!("right_panel.share_menu_title"))
    );
    assert!(matches!(
        &control_shared[1],
        MenuItem::Header(text)
            if text.as_ref() == tr!("right_panel.share_control_origin", origin = "https://example.com")
    ));
    assert!(matches!(
        &control_shared[2],
        MenuItem::Entry {
            label,
            selected: false,
            ..
        } if label.as_ref() == tr!("right_panel.share_with_task")
    ));
    assert!(matches!(
        &control_shared[3],
        MenuItem::Entry {
            label,
            selected: true,
            ..
        } if label.as_ref() == tr!("right_panel.share_allow_control")
    ));
    assert!(matches!(control_shared[4], MenuItem::Separator));
    assert!(matches!(
        &control_shared[5],
        MenuItem::Entry {
            label,
            destructive: true,
            ..
        } if label.as_ref() == tr!("right_panel.share_stop")
    ));

    let agent_meta = host_tools::SurfaceMetadata::agent(caller_id);
    let agent_items = RightPanel::build_surface_share_menu_items(
        WeakEntity::new_invalid(),
        surface_id,
        host_tools::PanelSurfaceKind::Terminal,
        Some(&agent_meta),
        "Agent terminal".into(),
        None,
        false,
        &ineligible_ctx,
        now,
    );
    assert_eq!(agent_items.len(), 2);
    assert!(
        matches!(&agent_items[0], MenuItem::Header(text) if text.as_ref() == tr!("right_panel.share_menu_title"))
    );
    assert!(matches!(
        &agent_items[1],
        MenuItem::Entry {
            label,
            icon: Some("icons/bot.svg"),
            disabled: true,
            ..
        } if label.as_ref() == tr!("right_panel.badge_agent")
    ));
}

#[test]
fn surface_badge_omits_agent_prefix_on_tabs() {
    let caller_id = Uuid::new_v4();
    let now = std::time::Instant::now();
    let agent_meta = host_tools::SurfaceMetadata::agent(caller_id);

    let unnamed_ctx = ShareContextSnapshot::default();
    assert_eq!(
        surface_badge_for_meta(&agent_meta, &unnamed_ctx, now),
        Some(SurfaceBadge {
            icon: "icons/bot.svg",
            label: None,
            tooltip: Some(tr!("right_panel.badge_agent")),
            tone: SurfaceBadgeTone::Accent,
        })
    );

    let mut caller_names = HashMap::new();
    caller_names.insert(caller_id, "Reviewer".into());
    let named_ctx = ShareContextSnapshot {
        is_group: true,
        caller_names,
        ..ShareContextSnapshot::default()
    };
    assert_eq!(
        surface_badge_for_meta(&agent_meta, &named_ctx, now),
        Some(SurfaceBadge {
            icon: "icons/bot.svg",
            label: Some("Reviewer".into()),
            tooltip: Some(tr!("right_panel.badge_agent_named", name = "Reviewer")),
            tone: SurfaceBadgeTone::Accent,
        })
    );

    let mut user_meta = host_tools::SurfaceMetadata::user();
    user_meta.grant_for_caller(caller_id, host_tools::AttachGrant::Control, None, None);
    assert_eq!(
        surface_badge_for_meta(&user_meta, &unnamed_ctx, now),
        Some(SurfaceBadge {
            icon: "icons/lock-open.svg",
            label: None,
            tooltip: Some(tr!("right_panel.badge_control")),
            tone: SurfaceBadgeTone::Control,
        })
    );

    let mut read_meta = host_tools::SurfaceMetadata::user();
    read_meta.grant_for_caller(caller_id, host_tools::AttachGrant::Read, None, None);
    assert_eq!(
        surface_badge_for_meta(&read_meta, &unnamed_ctx, now),
        Some(SurfaceBadge {
            icon: "icons/eye.svg",
            label: Some(tr!("right_panel.badge_shared")),
            tooltip: None,
            tone: SurfaceBadgeTone::Accent,
        })
    );

    let mut suspended_meta = host_tools::SurfaceMetadata::user();
    suspended_meta.suspended_origin_note = Some("https://example.com".into());
    assert_eq!(
        surface_badge_for_meta(&suspended_meta, &unnamed_ctx, now),
        Some(SurfaceBadge {
            icon: "icons/alert.svg",
            label: Some(tr!("right_panel.badge_suspended")),
            tooltip: None,
            tone: SurfaceBadgeTone::Warning,
        })
    );
}

#[test]
fn estimate_diff_line_height_handles_all_row_kinds_and_wrapping() {
    use crate::review_diff::{Line, LineKind, Source, parse_collected};

    let file_header = Line {
        file_index: 0,
        old_line: None,
        new_line: None,
        kind: LineKind::FileHeader,
        content: "src/lib.rs".into(),
        tokens: Vec::new(),
        emphasis: Vec::new(),
    };
    assert_eq!(estimate_diff_line_height(&file_header, 480.0, 13.0), 36.0);

    let patch = "\
diff --git a/src/lib.rs b/src/lib.rs
index 1111111..2222222 100644
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,3 +1,3 @@
 a
-b
+c
";
    let snapshot = parse_collected(Source::Uncommitted, "1\t1\tsrc/lib.rs\n", patch, false);
    assert!(
        snapshot
            .lines
            .iter()
            .all(|line| !matches!(line.kind, LineKind::Gap(_))),
        "expected compact patch fixture without gaps"
    );
    let full_patch = format!(
        "diff --git a/src/lib.rs b/src/lib.rs\nindex 1111111..2222222 100644\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1,20 +1,20 @@\n{}\n-old\n+new\n",
        (1..=19)
            .map(|i| format!(" line {i}"))
            .collect::<Vec<_>>()
            .join("\n"),
    );
    let full_snapshot =
        parse_collected(Source::Uncommitted, "1\t1\tsrc/lib.rs\n", &full_patch, true);
    let gap = full_snapshot
        .lines
        .iter()
        .find(|line| matches!(line.kind, LineKind::Gap(_)))
        .expect("expected a collapsed gap row");
    assert_eq!(estimate_diff_line_height(gap, 480.0, 13.0), 32.0);

    let short_hunk = Line {
        file_index: 0,
        old_line: None,
        new_line: None,
        kind: LineKind::HunkHeader,
        content: "@@ -1,3 +1,3 @@".into(),
        tokens: Vec::new(),
        emphasis: Vec::new(),
    };
    let wrapped_hunk = Line {
        content: format!(
            "@@ -1,3 +1,3 @@ {}",
            "fn very_long_symbol_name() ".repeat(8)
        ),
        ..short_hunk.clone()
    };
    assert_eq!(estimate_diff_line_height(&short_hunk, 480.0, 13.0), 24.0);
    assert!(estimate_diff_line_height(&wrapped_hunk, 360.0, 13.0) > 24.0);

    let short_meta = Line {
        file_index: 0,
        old_line: None,
        new_line: None,
        kind: LineKind::Meta,
        content: "Binary files differ".into(),
        tokens: Vec::new(),
        emphasis: Vec::new(),
    };
    let wrapped_meta = Line {
        content: "meta information ".repeat(12),
        ..short_meta.clone()
    };
    assert_eq!(estimate_diff_line_height(&short_meta, 480.0, 13.0), 24.0);
    assert!(estimate_diff_line_height(&wrapped_meta, 360.0, 13.0) > 24.0);

    let short_context = Line {
        file_index: 0,
        old_line: Some(1),
        new_line: Some(1),
        kind: LineKind::Context,
        content: "let x = 1;".into(),
        tokens: Vec::new(),
        emphasis: Vec::new(),
    };
    let short_add = Line {
        kind: LineKind::Addition,
        ..short_context.clone()
    };
    let short_del = Line {
        kind: LineKind::Deletion,
        ..short_context.clone()
    };
    let row_13 = (13.0f32 * 1.5).round();
    let row_16 = (16.0f32 * 1.5).round();
    assert_eq!(
        estimate_diff_line_height(&short_context, 480.0, 13.0),
        row_13
    );
    assert_eq!(estimate_diff_line_height(&short_add, 480.0, 13.0), row_13);
    assert_eq!(estimate_diff_line_height(&short_del, 480.0, 13.0), row_13);
    assert_eq!(
        estimate_diff_line_height(&short_context, 480.0, 16.0),
        row_16
    );

    let long_code = Line {
        content: "let value = compute_something(arg_one, arg_two, arg_three); ".repeat(4),
        ..short_add
    };
    let wide_h = estimate_diff_line_height(&long_code, 900.0, 13.0);
    let narrow_h = estimate_diff_line_height(&long_code, 300.0, 13.0);
    let larger_font_h = estimate_diff_line_height(&long_code, 300.0, 16.0);
    assert!(narrow_h > wide_h);
    assert!(larger_font_h > narrow_h);
}

#[gpui::test]
fn diff_list_size_hints_report_full_extent_and_update_on_gap_splice(cx: &mut gpui::TestAppContext) {
    struct DiffHintHarness {
        list_state: ListState,
        row_heights: Vec<f32>,
    }

    impl Render for DiffHintHarness {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let heights = self.row_heights.clone();
            div().w(px(480.0)).h(px(300.0)).child(
                list(self.list_state.clone(), move |index, _, _| {
                    let h = heights.get(index).copied().unwrap_or(20.0);
                    div().w_full().h(px(h)).into_any_element()
                })
                .size_full(),
            )
        }
    }

    let lines = (0..220)
        .map(|i| {
            let (kind, content) = match i {
                0 => (
                    crate::review_diff::LineKind::FileHeader,
                    "src/big.rs".into(),
                ),
                1 => (
                    crate::review_diff::LineKind::HunkHeader,
                    "@@ -1,220 +1,220 @@".into(),
                ),
                _ => (
                    crate::review_diff::LineKind::Context,
                    format!("let line_{i} = {i};"),
                ),
            };
            crate::review_diff::Line {
                file_index: 0,
                old_line: Some(i as u32),
                new_line: Some(i as u32),
                kind,
                content,
                tokens: Vec::new(),
                emphasis: Vec::new(),
            }
        })
        .collect::<Vec<_>>();
    let mut row_heights = lines
        .iter()
        .map(|line| estimate_diff_line_height(line, 480.0, 13.0))
        .collect::<Vec<_>>();
    let expected_total: f32 = row_heights.iter().sum();

    let list_state = ListState::new(0, ListAlignment::Top, px(512.0));
    list_state.reset(lines.len());
    list_state.set_size_hints(0..lines.len(), row_heights.iter().map(|h| Some(px(*h))));

    let (harness, cx) = cx.add_window_view(|_, _| DiffHintHarness {
        list_state: list_state.clone(),
        row_heights: row_heights.clone(),
    });
    cx.run_until_parked();

    let expected_max = px(expected_total - 300.0);
    assert_eq!(list_state.max_offset_for_scrollbar().y, expected_max);
    assert!(
        expected_max > px(1000.0),
        "expected full extent beyond initial 512px overdraw, got {expected_max:?}"
    );

    // Simulate expanding a gap row into 40 code rows via splice + set_size_hints.
    let gap_index = 2;
    let added = 40;
    let new_heights = vec![20.0; added];
    row_heights.splice(gap_index..gap_index + 1, new_heights.iter().copied());
    harness.update(cx, |view, cx| {
        view.row_heights = row_heights.clone();
        view.list_state.splice(gap_index..gap_index + 1, added);
        view.list_state.set_size_hints(
            gap_index..gap_index + added,
            new_heights.iter().map(|h| Some(px(*h))),
        );
        cx.notify();
    });
    cx.run_until_parked();

    let expected_after_splice = px(row_heights.iter().sum::<f32>() - 300.0);
    assert_eq!(
        list_state.max_offset_for_scrollbar().y,
        expected_after_splice
    );

    // Diff tree list keeps uniform 30px hints across remeasure reset.
    let tree_list =
        ListState::new(0, ListAlignment::Top, px(180.0)).with_uniform_item_height(px(30.0));
    tree_list.reset_with_uniform_height(50, px(30.0));
    let (tree_harness, cx) = cx.add_window_view(|_, _| DiffHintHarness {
        list_state: tree_list.clone(),
        row_heights: vec![30.0; 50],
    });
    cx.run_until_parked();
    assert_eq!(
        tree_list.max_offset_for_scrollbar().y,
        px(50.0 * 30.0 - 300.0)
    );
    tree_harness.update(cx, |view, cx| {
        view.list_state.reset_with_uniform_height(50, px(30.0));
        cx.notify();
    });
    cx.run_until_parked();
    assert_eq!(
        tree_list.max_offset_for_scrollbar().y,
        px(50.0 * 30.0 - 300.0)
    );
}

#[test]
fn split_breadcrumb_path_formats_parent_directories_and_filename() {
    assert_eq!(
        files::split_breadcrumb_path("src/app.rs"),
        (Some("src".into()), "app.rs".into())
    );
    assert_eq!(
        files::split_breadcrumb_path("src/app/right_panel/editor.rs"),
        (Some("src / app / right_panel".into()), "editor.rs".into())
    );
    assert_eq!(
        files::split_breadcrumb_path("Cargo.toml"),
        (None, "Cargo.toml".into())
    );
}

#[gpui::test]
fn cached_panel_delivers_clicks_to_nested_simulator_screen(cx: &mut gpui::TestAppContext) {
    use gpui::{
        Bounds, Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels,
        Point, StyleRefinement, canvas, point, px,
    };

    struct FakeSim {
        focus: FocusHandle,
        picture: Rc<Cell<Bounds<Pixels>>>,
        downs: Rc<Cell<usize>>,
        moves: Rc<Cell<usize>>,
        ups: Rc<Cell<usize>>,
        last_uv: Rc<Cell<Option<(f64, f64)>>>,
    }

    impl Render for FakeSim {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let picture = self.picture.clone();
            let view = cx.entity().downgrade();
            div()
                .id("fake-sim-surface")
                .flex_1()
                .min_h_0()
                .w_full()
                .flex()
                .flex_col()
                .child(div().h(px(40.0)).flex_none())
                .child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .id("fake-sim-screen")
                                .track_focus(&self.focus)
                                .tab_index(0)
                                .flex_1()
                                .min_h_0()
                                .relative()
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, event: &MouseDownEvent, window, cx| {
                                        window.focus(&this.focus, cx);
                                        this.downs.set(this.downs.get() + 1);
                                        let pic = this.picture.get();
                                        let u = f64::from(
                                            (event.position.x - pic.origin.x) / pic.size.width,
                                        );
                                        let v = f64::from(
                                            (event.position.y - pic.origin.y) / pic.size.height,
                                        );
                                        this.last_uv.set(Some((u, v)));
                                    }),
                                )
                                .child(
                                    canvas(
                                        move |bounds, _, _| {
                                            picture.set(bounds);
                                        },
                                        move |_, _, window, _| {
                                            let moving = view.clone();
                                            window.on_mouse_event(
                                                move |_: &MouseMoveEvent, phase, _, cx| {
                                                    if phase.bubble() {
                                                        let _ = moving.update(cx, |this, _| {
                                                            this.moves.set(this.moves.get() + 1);
                                                        });
                                                    }
                                                },
                                            );
                                            window.on_mouse_event(
                                                move |event: &MouseUpEvent, phase, _, cx| {
                                                    if phase.bubble()
                                                        && event.button == MouseButton::Left
                                                    {
                                                        let _ = view.update(cx, |this, _| {
                                                            this.ups.set(this.ups.get() + 1);
                                                        });
                                                    }
                                                },
                                            );
                                        },
                                    )
                                    .size_full(),
                                ),
                        )
                        .child(div().h(px(48.0)).flex_none()),
                )
        }
    }

    struct FakeRightPanel {
        sim: Entity<FakeSim>,
    }

    impl Render for FakeRightPanel {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .id("fake-right-panel")
                .w(px(400.0))
                .h_full()
                .flex_none()
                .flex()
                .flex_col()
                .min_w_0()
                .relative()
                .child(div().h(px(38.0)).flex_none())
                .child(self.sim.clone())
        }
    }

    struct FakeRoot {
        panel: Entity<FakeRightPanel>,
        tick: usize,
    }

    impl Render for FakeRoot {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let _ = self.tick;
            div()
                .size_full()
                .flex()
                .child(div().flex_1().h_full())
                .child(
                    div()
                        .h_full()
                        .flex_none()
                        .w(px(400.0))
                        .flex()
                        .relative()
                        .child(
                            self.panel.clone().cached(
                                StyleRefinement::default()
                                    .absolute()
                                    .top_0()
                                    .right_0()
                                    .w(px(400.0))
                                    .h_full(),
                            ),
                        ),
                )
        }
    }

    let downs = Rc::new(Cell::new(0usize));
    let moves = Rc::new(Cell::new(0usize));
    let ups = Rc::new(Cell::new(0usize));
    let last_uv = Rc::new(Cell::new(None));
    let picture = Rc::new(Cell::new(Bounds::default()));
    let (d, m, u, uv, pic) = (
        downs.clone(),
        moves.clone(),
        ups.clone(),
        last_uv.clone(),
        picture.clone(),
    );

    let (root, cx) = cx.add_window_view(|_, cx| {
        let sim = cx.new(|cx| FakeSim {
            focus: cx.focus_handle(),
            picture: pic,
            downs: d,
            moves: m,
            ups: u,
            last_uv: uv,
        });
        let panel = cx.new(|_| FakeRightPanel { sim });
        FakeRoot { panel, tick: 0 }
    });
    cx.run_until_parked();

    let bounds = picture.get();
    assert!(
        bounds.size.width > px(100.0) && bounds.size.height > px(100.0),
        "unexpected screen bounds: {bounds:?}"
    );
    let center: Point<Pixels> = point(
        bounds.origin.x + bounds.size.width * 0.5,
        bounds.origin.y + bounds.size.height * 0.5,
    );

    // Trigger a root redraw without notifying the cached panel (cache hit).
    root.update(cx, |root, cx| {
        root.tick += 1;
        cx.notify();
    });
    cx.run_until_parked();

    cx.simulate_mouse_move(center, None, Modifiers::default());
    cx.simulate_mouse_down(center, MouseButton::Left, Modifiers::default());
    cx.run_until_parked();
    cx.simulate_mouse_up(center, MouseButton::Left, Modifiers::default());
    cx.run_until_parked();

    assert_eq!(downs.get(), 1, "mouse_down should fire after cached replay");
    assert_eq!(ups.get(), 1, "mouse_up should fire after cached replay");
    assert!(
        moves.get() >= 1,
        "mouse_moved should fire after cached replay"
    );
    let (cu, cv) = last_uv.get().expect("uv recorded");
    assert!((cu - 0.5).abs() < 0.01 && (cv - 0.5).abs() < 0.01);
}

#[test]
fn a_run_owns_the_tabs_it_opened_and_no_others() {
    use host_tools::{PanelSurfaceKind, SurfaceMetadata};

    let (run, chat) = (Uuid::from_u128(1), Uuid::from_u128(2));
    let ids: Vec<Uuid> = (10..16).map(Uuid::from_u128).collect();
    let surfaces = [
        RightPanelSurface::Files,
        RightPanelSurface::Browser(ids[0]),
        RightPanelSurface::Browser(ids[1]),
        RightPanelSurface::Terminal(ids[2]),
        RightPanelSurface::Terminal(ids[3]),
        RightPanelSurface::Simulator(ids[4]),
        // A tab without an entry is the user's.
        RightPanelSurface::Terminal(ids[5]),
    ];
    let mut meta = HashMap::from([
        (ids[0], SurfaceMetadata::agent(run)),
        (ids[1], SurfaceMetadata::agent(chat)),
        (ids[2], SurfaceMetadata::agent(run)),
        (ids[3], SurfaceMetadata::user()),
        (ids[4], SurfaceMetadata::agent(run)),
    ]);
    assert_eq!(
        agent_tabs(&surfaces, &meta, run),
        [
            (ids[0], PanelSurfaceKind::Browser),
            (ids[2], PanelSurfaceKind::Terminal),
            (ids[4], PanelSurfaceKind::Simulator),
        ]
    );

    // A group member that leaves hands its terminals to the user, nothing else.
    assert!(detach_agent_terminals_in(&surfaces, &mut meta, run));
    assert_eq!(
        agent_tabs(&surfaces, &meta, run),
        [
            (ids[0], PanelSurfaceKind::Browser),
            (ids[4], PanelSurfaceKind::Simulator),
        ]
    );
    assert!(!detach_agent_terminals_in(&surfaces, &mut meta, run));
}

#[test]
fn a_hidden_session_keeps_its_tab_and_closes_the_panel_after_the_last() {
    let (own, opened) = (Uuid::from_u128(1), Uuid::from_u128(2));
    let mut state = RightPanelSessionState::empty(true);
    state.surfaces = vec![
        RightPanelSurface::Browser(opened),
        RightPanelSurface::Terminal(own),
    ];
    state.surface_meta = HashMap::from([
        (own, host_tools::SurfaceMetadata::user()),
        (
            opened,
            host_tools::SurfaceMetadata::agent(Uuid::from_u128(3)),
        ),
    ]);
    state.active_surface = Some(1);

    state.remove_surface(0);
    assert_eq!(state.surfaces, [RightPanelSurface::Terminal(own)]);
    assert_eq!(state.active_surface, Some(0));
    assert!(state.visible);
    assert!(!state.surface_meta.contains_key(&opened));

    state.pending_tab_reveal = Some(0);
    state.remove_surface(0);
    assert_eq!(state.active_surface, None);
    assert_eq!(state.pending_tab_reveal, None);
    assert!(!state.visible);
    assert!(state.surface_meta.is_empty());
}
