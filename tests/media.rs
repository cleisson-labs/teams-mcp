use serde_json::json;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use teams_mcp::media::{
    FileMode, FileTarget, FileVariant, GetFileArgs, MediaOutcome, build_ams_outcome,
    build_graph_outcome, parse_file_target, sanitize_filename,
};

#[test]
fn parse_file_target_classifies_ams_graph_and_sharepoint_and_rejects_unsafe_urls() {
    match parse_file_target("https://us-api.asm.skype.com/v1/objects/0-eus-d1-abc/views/imgo")
        .unwrap()
    {
        FileTarget::Ams {
            original_url,
            preview_url,
            object_id,
        } => {
            assert_eq!(object_id, "0-eus-d1-abc");
            assert_eq!(
                original_url,
                "https://us-api.asm.skype.com/v1/objects/0-eus-d1-abc/views/imgpsh_fullsize"
            );
            assert_eq!(
                preview_url,
                "https://us-api.asm.skype.com/v1/objects/0-eus-d1-abc/views/imgo"
            );
        }
        other => panic!("expected AMS, got {other:?}"),
    }

    match parse_file_target(
        "https://us-prod.asyncgw.teams.microsoft.com/v1/11111111-1111-1111-1111-111111111111/objects/0-eus-d2-xyz/views/imgpsh_fullsize",
    )
    .unwrap()
    {
        FileTarget::Ams {
            original_url,
            preview_url,
            ..
        } => {
            assert!(original_url.ends_with("/views/imgpsh_fullsize"));
            assert!(preview_url.ends_with("/views/imgo"));
        }
        other => panic!("expected AMS v2, got {other:?}"),
    }

    match parse_file_target("https://contoso-my.sharepoint.com/personal/u/Documents/report.xlsx")
        .unwrap()
    {
        FileTarget::SharePointUrl { share_id, .. } => {
            assert!(share_id.starts_with("u!"));
            assert!(!share_id.contains('='));
            assert!(!share_id.contains('+'));
            assert!(!share_id.contains('/'));
        }
        other => panic!("expected SharePointUrl, got {other:?}"),
    }

    match parse_file_target("https://graph.microsoft.com/v1.0/drives/b!drive123/items/01ITEM999")
        .unwrap()
    {
        FileTarget::GraphDriveItem { drive_id, item_id } => {
            assert_eq!(drive_id, "b!drive123");
            assert_eq!(item_id, "01ITEM999");
        }
        other => panic!("expected GraphDriveItem, got {other:?}"),
    }

    for bad in [
        "http://us-api.asm.skype.com/v1/objects/a/views/imgo",
        "https://us-api.asm.skype.com:8443/v1/objects/a/views/imgo",
        "https://user@us-api.asm.skype.com/v1/objects/a/views/imgo",
        "https://us-api.asm.skype.com.evil.test/v1/objects/a/views/imgo",
        "https://evil.sharepoint.com.attacker.test/doc.pdf",
        "https://graph.microsoft.com/v1.0/me/drive",
        "https://example.test/image.png",
    ] {
        assert!(parse_file_target(bad).is_err(), "should reject {bad}");
    }
}

#[test]
fn ams_outcomes_support_auto_image_block_metadata_and_private_download() {
    let png_bytes = b"\x89PNG\r\n\x1a\nfake-png-body";
    let args = GetFileArgs {
        url: "https://us-api.asm.skype.com/v1/objects/0-eus-d1-abc/views/imgo".into(),
        mode: FileMode::Auto,
        variant: FileVariant::Original,
        max_chars: 20_000,
    };

    // Magic-byte sniffing works even when Content-Type is generic octet-stream.
    let auto = build_ams_outcome(
        &args,
        "0-eus-d1-abc",
        Some((png_bytes.to_vec(), Some("application/octet-stream".into()))),
    )
    .unwrap();
    assert_eq!(auto.data["source"], "ams");
    assert_eq!(auto.data["mimeType"], "image/png");
    assert_eq!(auto.data["variant"], "original");
    assert!(auto.image.is_some());
    let (b64, mime) = auto.image.unwrap();
    assert_eq!(mime, "image/png");
    assert!(!b64.is_empty());

    // HTML login page returned for AMS image fails closed with AUTH_REQUIRED.
    let html_err = build_ams_outcome(
        &args,
        "0-eus-d1-abc",
        Some((
            b"<html>Sign in</html>".to_vec(),
            Some("text/html; charset=utf-8".into()),
        )),
    )
    .unwrap_err();
    assert_eq!(html_err.code, "AUTH_REQUIRED");

    // Download mode writes a private 0700/0600 temp file and returns localPath.
    let dl_args = GetFileArgs {
        mode: FileMode::Download,
        ..args.clone()
    };
    let dl = build_ams_outcome(
        &dl_args,
        "0-eus-d1-abc",
        Some((png_bytes.to_vec(), Some("image/png".into()))),
    )
    .unwrap();
    let local_path = dl.data["localPath"].as_str().expect("localPath present");
    let path = std::path::Path::new(local_path);
    assert_eq!(fs::read(path).unwrap(), png_bytes);
    #[cfg(unix)]
    {
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
    }
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn graph_outcomes_handle_text_truncation_nul_guard_binary_preview_and_size_caps() {
    let text_item = json!({
        "id": "item-1",
        "name": "notes.md",
        "size": 120,
        "webUrl": "https://contoso-my.sharepoint.com/personal/u/notes.md",
        "file": { "mimeType": "text/markdown" },
        "@microsoft.graph.downloadUrl": "https://contoso-my.sharepoint.com/download/1"
    });
    let args = GetFileArgs {
        url: "https://contoso-my.sharepoint.com/personal/u/notes.md".into(),
        mode: FileMode::Auto,
        variant: FileVariant::Original,
        max_chars: 10,
    };
    let MediaOutcome { data, image } = build_graph_outcome(
        &args,
        &text_item,
        Some((b"0123456789abcdef".to_vec(), Some("text/markdown".into()))),
        false,
    )
    .unwrap();
    assert!(image.is_none());
    assert_eq!(data["content"], "0123456789");
    assert_eq!(data["truncated"], true);

    // NUL byte inside supposed text file falls back to binary metadata instead of garbage text.
    let nul_out = build_graph_outcome(
        &args,
        &text_item,
        Some((b"abc\0def".to_vec(), Some("text/plain".into()))),
        false,
    )
    .unwrap();
    assert!(nul_out.data.get("content").is_none());
    assert_eq!(nul_out.data["kind"], "binary");

    // Binary XLSX in auto/original returns metadata with guidance (no inline dump).
    let xlsx_item = json!({
        "id": "item-2",
        "name": "budget.xlsx",
        "size": 45000,
        "webUrl": "https://contoso-my.sharepoint.com/personal/u/budget.xlsx",
        "file": { "mimeType": "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" },
        "@microsoft.graph.downloadUrl": "https://contoso-my.sharepoint.com/download/2"
    });
    let xlsx_meta = build_graph_outcome(&args, &xlsx_item, None, true).unwrap();
    assert!(xlsx_meta.image.is_none());
    assert_eq!(xlsx_meta.data["kind"], "binary");
    assert!(
        xlsx_meta.data["note"]
            .as_str()
            .unwrap()
            .contains("download")
    );

    // Preview variant on XLSX returns native image block.
    let preview_args = GetFileArgs {
        variant: FileVariant::Preview,
        ..args.clone()
    };
    let preview_out = build_graph_outcome(
        &preview_args,
        &xlsx_item,
        Some((b"\xff\xd8\xff\xe0jpeg".to_vec(), Some("image/jpeg".into()))),
        true,
    )
    .unwrap();
    assert_eq!(preview_out.image.unwrap().1, "image/jpeg");
    assert_eq!(preview_out.data["variant"], "preview");

    // Blocked download policy returns ACCESS_DENIED.
    let blocked = json!({
        "id": "item-3",
        "name": "secret.pdf",
        "size": 1000,
        "file": { "mimeType": "application/pdf" },
        "blocksDownload": true
    });
    let err = build_graph_outcome(&args, &blocked, None, false).unwrap_err();
    assert_eq!(err.code, "ACCESS_DENIED");
}

#[test]
fn sanitize_filename_strips_traversal_and_bounds_length() {
    assert_eq!(
        sanitize_filename("../../evil/my report (1).xlsx", "item1", Some("xlsx")),
        "item1-my_report__1_.xlsx"
    );
    assert_eq!(sanitize_filename("...", "item1", Some("PNG")), "item1.png");
    let huge = format!("{}.pdf", "a".repeat(200));
    let safe = sanitize_filename(&huge, "item1", Some("pdf"));
    assert!(safe.len() <= 120);
    assert!(safe.ends_with(".pdf"));
}
