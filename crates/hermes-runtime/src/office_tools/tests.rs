use std::fs;
use std::path::Path;

use serde_json::json;

use super::*;
use crate::doc_extract::{extract_document_bytes, parse_xml, ZipArchive, MAX_DOCUMENT_BYTES};
use crate::excel_tools::write_file_atomically;

fn assert_all_xml_parts_well_formed(path: &Path, kind: &str) {
    let data = fs::read(path).expect("read archive");
    let zip = ZipArchive::from_bytes(&data, kind).expect("valid zip");
    for name in zip.entry_names() {
        if name.ends_with(".xml") || name.ends_with(".rels") {
            let bytes = zip.read_entry(name).expect("read zip entry");
            parse_xml(&bytes, name)
                .unwrap_or_else(|e| panic!("invalid XML in {kind} part '{name}': {e}"));
        }
    }
}

#[test]
fn roundtrips_docx_markdown_and_blocks_and_enforces_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let md = "# Финансовый отчёт\n\nФайл: **C:\\Temp\\hsr\\financial_stats_example.xlsx** и формула `=SUM(B2:B10)`.\n\n- Пункт *первый*\n- Пункт **второй**\n\n1. Шаг 1\n2. Шаг 2\n\n| Месяц | Выручка |\n|---|---|\n| Январь | 100 |\n| Февраль | 150 |\n\n> Важное примечание\n\n```python\nx = 1 + 2\n```\n";

    let write_res = docx_write(
        dir.path(),
        None,
        &json!({
            "path": "reports/summary.docx",
            "title": "Итоги года",
            "subtitle": "Автоматический отчёт",
            "content": md
        }),
    );
    assert_eq!(write_res["status"], "ok", "{write_res}");
    assert_eq!(write_res["tables_written"], 1);

    let full_path = dir.path().join("reports/summary.docx");
    assert_all_xml_parts_well_formed(&full_path, "DOCX");

    let read_res = docx_read(dir.path(), None, &json!({"path": "reports/summary.docx"}));
    assert!(read_res.get("error").is_none(), "{read_res}");
    let paras = read_res["paragraphs"].as_array().unwrap();
    assert!(paras.iter().any(|p| p == "Итоги года"), "{paras:?}");
    assert!(
        paras.iter().any(|p| p
            .as_str()
            .is_some_and(|s| s.contains(r"C:\Temp\hsr\financial_stats_example.xlsx"))),
        "{paras:?}"
    );
    assert_eq!(read_res["table_count"], 1);
    assert_eq!(
        read_res["tables"][0],
        json!([["Месяц", "Выручка"], ["Январь", "100"], ["Февраль", "150"]])
    );

    // Also readable via read_file's doc_extract
    let extracted = extract_document_bytes(
        &fs::read(&full_path).unwrap(),
        &full_path,
        "reports/summary.docx",
    )
    .unwrap();
    assert!(extracted.contains("Финансовый отчёт"));
    assert!(extracted.contains("Февраль"));

    // Structured blocks API
    let blocks_res = docx_write(
        dir.path(),
        None,
        &json!({
            "path": "reports/structured.docx",
            "blocks": [
                {"type": "heading", "level": 1, "text": "Overview"},
                {"type": "paragraph", "runs": [{"text": "Bold ", "bold": true}, {"text": "Blue", "color": "1F4E79"}]},
                {"type": "bullets", "items": ["Alpha", "Beta"]},
                {"type": "numbered", "items": ["First", "Second"]},
                {"type": "page_break"},
                {"type": "table", "headers": ["K", "V"], "rows": [["A", 1]]}
            ]
        }),
    );
    assert_eq!(blocks_res["status"], "ok", "{blocks_res}");
    assert_all_xml_parts_well_formed(&dir.path().join("reports/structured.docx"), "DOCX");

    // Workspace escape refused
    let escaped = docx_write(
        dir.path(),
        None,
        &json!({"path": "../outside.docx", "content": "nope"}),
    );
    assert!(escaped["error"].as_str().is_some());
}

#[test]
fn roundtrips_pptx_slides_tables_columns_and_notes_and_enforces_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let write_res = pptx_write(
        dir.path(),
        None,
        &json!({
            "path": "decks/q3_review.pptx",
            "title": "Q3 Business Review",
            "theme": "corporate",
            "slides": [
                {
                    "title": "Квартальный отчёт Q3",
                    "subtitle": "Финансовые итоги и планы"
                },
                {
                    "title": "Ключевые метрики",
                    "subtitle": "Рост по всем направлениям",
                    "bullets": [
                        "**Выручка**: +24% г/г",
                        "Файл: `C:\\Temp\\hsr\\financial_stats_example.xlsx`"
                    ],
                    "table": {
                        "headers": ["Месяц", "План", "Факт"],
                        "rows": [
                            ["Июль", 100, 112],
                            ["Август", 110, 128]
                        ]
                    },
                    "notes": "Подчеркнуть перевыполнение плана в августе."
                },
                {
                    "title": "Сравнение вариантов",
                    "left": {
                        "title": "Вариант A",
                        "bullets": ["Быстрый запуск", "Низкий бюджет"]
                    },
                    "right": {
                        "title": "Вариант B",
                        "bullets": ["Полная автоматизация", "Масштабирование"]
                    }
                }
            ]
        }),
    );
    assert_eq!(write_res["status"], "ok", "{write_res}");
    assert_eq!(write_res["slides_written"], 3);
    assert_eq!(write_res["notes_written"], 1);

    let full_path = dir.path().join("decks/q3_review.pptx");
    assert_all_xml_parts_well_formed(&full_path, "PPTX");

    // Verify PowerPoint-critical ECMA-376 invariants (valid viewProps, app.xml order,
    // notesMaster placeholders + notesStyle, no extraneous theme rel on presentation.xml).
    let raw_pptx = fs::read(&full_path).unwrap();
    let pptx_zip = ZipArchive::from_bytes(&raw_pptx, "PPTX").unwrap();
    let view_props_str =
        String::from_utf8(pptx_zip.read_entry("ppt/viewProps.xml").unwrap()).unwrap();
    assert!(view_props_str.contains("<p:cSldViewPr>"));
    let app_xml_str = String::from_utf8(pptx_zip.read_entry("docProps/app.xml").unwrap()).unwrap();
    assert!(
        app_xml_str.find("<Slides>").unwrap() < app_xml_str.find("<Application>").unwrap(),
        "app.xml must place <Slides> before <Application>:\n{app_xml_str}"
    );
    let pres_rels_str = String::from_utf8(
        pptx_zip
            .read_entry("ppt/_rels/presentation.xml.rels")
            .unwrap(),
    )
    .unwrap();
    assert!(!pres_rels_str.contains("relationships/theme"));
    let notes_master_str = String::from_utf8(
        pptx_zip
            .read_entry("ppt/notesMasters/notesMaster1.xml")
            .unwrap(),
    )
    .unwrap();
    assert!(notes_master_str.contains(r#"type="sldImg""#));
    assert!(notes_master_str.contains(r#"type="body" idx="1""#));
    assert!(notes_master_str.contains("<p:notesStyle>"));
    let notes_slide_str = String::from_utf8(
        pptx_zip
            .read_entry("ppt/notesSlides/notesSlide2.xml")
            .unwrap(),
    )
    .unwrap();
    assert!(notes_slide_str.contains(r#"type="sldImg""#));
    assert!(notes_slide_str.contains(r#"type="body" idx="1""#));

    let read_res = pptx_read(dir.path(), None, &json!({"path": "decks/q3_review.pptx"}));
    assert!(read_res.get("error").is_none(), "{read_res}");
    assert_eq!(read_res["slide_count"], 3);
    let slides = read_res["slides"].as_array().unwrap();
    assert_eq!(slides[0]["title"], "Квартальный отчёт Q3");
    assert_eq!(slides[1]["title"], "Ключевые метрики");
    assert_eq!(
        slides[1]["notes"],
        "Подчеркнуть перевыполнение плана в августе."
    );
    assert_eq!(
        slides[1]["tables"][0],
        json!([
            ["Месяц", "План", "Факт"],
            ["Июль", "100", "112"],
            ["Август", "110", "128"]
        ])
    );
    assert!(slides[2]["texts"]
        .as_array()
        .unwrap()
        .iter()
        .any(|t| t == "Вариант B"));

    // Also readable via read_file's doc_extract
    let extracted = extract_document_bytes(
        &fs::read(&full_path).unwrap(),
        &full_path,
        "decks/q3_review.pptx",
    )
    .unwrap();
    assert!(extracted.contains("# ── Slide 1 ──"));
    assert!(extracted.contains("Квартальный отчёт Q3"));
    assert!(extracted.contains("Сравнение вариантов"));

    // Workspace escape refused
    let escaped = pptx_write(
        dir.path(),
        None,
        &json!({"path": "../outside.pptx", "slides": [{"title": "x"}]}),
    );
    assert!(escaped["error"].as_str().is_some());
}

#[test]
fn docx_write_markdown_tables_lists_headings_code_and_quotes_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let md = "\
# Ежеквартальный отчёт

Вводный абзац с **жирным**, *курсивом* и `inline_code`.

## Показатели

| Квартал | Выручка | Рост |
| :--- | ---: | :---: |
| Q1 | 100 | +10% |
| Q2 | 125 | +25% |

- Первый пункт списка
- Второй пункт списка
1. Шаг один
2. Шаг два

> Важная цитата руководства

```rust
fn main() {}
```";
    let res = docx_write(
        dir.path(),
        None,
        &json!({
            "path": "reports/markdown_doc.docx",
            "title": "Отчёт",
            "content": md
        }),
    );
    assert_eq!(res["status"], "ok", "{res}");
    let full_path = dir.path().join("reports/markdown_doc.docx");
    assert_all_xml_parts_well_formed(&full_path, "DOCX");

    let read_res = docx_read(
        dir.path(),
        None,
        &json!({"path": "reports/markdown_doc.docx"}),
    );
    assert!(read_res.get("error").is_none(), "{read_res}");
    let paragraphs = read_res["paragraphs"].as_array().unwrap();
    assert!(paragraphs.iter().any(|p| p == "Ежеквартальный отчёт"));
    assert!(paragraphs.iter().any(|p| p == "Первый пункт списка"));
    assert!(paragraphs.iter().any(|p| p == "Шаг два"));
    assert!(paragraphs.iter().any(|p| p == "Важная цитата руководства"));
    assert!(paragraphs.iter().any(|p| p == "fn main() {}"));
    let tables = read_res["tables"].as_array().unwrap();
    assert_eq!(tables.len(), 1);
    assert_eq!(
        tables[0],
        json!([
            ["Квартал", "Выручка", "Рост"],
            ["Q1", "100", "+10%"],
            ["Q2", "125", "+25%"]
        ])
    );
}

#[test]
fn office_atomic_write_preserves_existing_file_on_failure_and_leaves_no_temp_files() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("existing.docx");
    fs::write(&target, b"ORIGINAL-CONTENT").unwrap();

    let err = write_file_atomically(&target, |file| {
        file.write_all(b"PARTIAL-DATA").unwrap();
        Err("simulated mid-write failure".into())
    });
    assert!(err.is_err());
    assert_eq!(fs::read(&target).unwrap(), b"ORIGINAL-CONTENT");

    // No leftover temporary files remain in the directory.
    let names: Vec<String> = fs::read_dir(dir.path())
        .unwrap()
        .filter_map(|e| e.ok().and_then(|e| e.file_name().into_string().ok()))
        .collect();
    assert_eq!(names, vec!["existing.docx".to_owned()]);

    // Atomic overwrite succeeds cleanly and replaces contents.
    write_file_atomically(&target, |file| {
        file.write_all(b"NEW-CONTENT").map_err(|e| e.to_string())
    })
    .unwrap();
    assert_eq!(fs::read(&target).unwrap(), b"NEW-CONTENT");
}

#[test]
fn office_tools_reject_protected_paths_and_corrupt_or_oversized_or_zipbomb_archives() {
    let dir = tempfile::tempdir().unwrap();

    // 1. Protected repository/credential/profile directories are refused even inside workspace.
    for bad in [
        ".git/config.docx",
        ".ssh/id_rsa.docx",
        ".hsr/config.yaml",
        ".hermes/auth.json",
        ".env",
    ] {
        let w = docx_write(dir.path(), None, &json!({"path": bad, "paragraphs": ["x"]}));
        assert!(w["error"].as_str().is_some(), "expected refusal for {bad}");
        assert!(!dir.path().join(bad).exists());
        let p = pptx_write(
            dir.path(),
            None,
            &json!({"path": bad, "slides": [{"title": "x"}]}),
        );
        assert!(p["error"].as_str().is_some(), "expected refusal for {bad}");
    }

    // 1b. A custom active profile directory outside ~/.hsr / ~/.hermes is also protected.
    let custom_profile = dir.path().join("my-custom-profile");
    fs::create_dir_all(&custom_profile).unwrap();
    let custom_docx = docx_write(
        dir.path(),
        Some(&custom_profile),
        &json!({"path": "my-custom-profile/notes.docx", "content": "x"}),
    );
    assert_eq!(custom_docx["status"], "error");
    assert!(custom_docx["error"].as_str().is_some());
    assert!(!custom_profile.join("notes.docx").exists());
    let custom_pptx = pptx_write(
        dir.path(),
        Some(&custom_profile),
        &json!({"path": "my-custom-profile/deck.pptx", "slides": [{"title": "x"}]}),
    );
    assert_eq!(custom_pptx["status"], "error");
    assert!(custom_pptx["error"].as_str().is_some());
    assert!(!custom_profile.join("deck.pptx").exists());

    let missing_docx = docx_read(dir.path(), None, &json!({"path": "missing.docx"}));
    assert_eq!(missing_docx["status"], "error");
    let missing_pptx = pptx_read(dir.path(), None, &json!({"path": "missing.pptx"}));
    assert_eq!(missing_pptx["status"], "error");

    // 2. Corrupt / truncated archive returns a clean error without panicking.
    let corrupt = dir.path().join("broken.docx");
    fs::write(&corrupt, b"PK\x03\x04not-a-real-zip").unwrap();
    let bad_docx = docx_read(dir.path(), None, &json!({"path": "broken.docx"}));
    assert!(bad_docx["error"].as_str().is_some());
    let bad_pptx = pptx_read(dir.path(), None, &json!({"path": "broken.docx"}));
    assert!(bad_pptx["error"].as_str().is_some());

    // 3. Multi-entry zip bomb: 6 slides x 10 MiB of compressible text (~60 MiB uncompressed
    //    total > 50 MiB budget, while compressed ZIP is tiny). Must be rejected!
    let bomb_path = dir.path().join("bomb.pptx");
    let chunk = "A".repeat(10 * 1024 * 1024);
    let entries: Vec<(String, String)> = (1..=6)
        .map(|n| {
            (
                format!("ppt/slides/slide{n}.xml"),
                format!("<p>{chunk}</p>"),
            )
        })
        .collect();
    write_zip_entries(&bomb_path, &entries).unwrap();
    assert!(
        fs::metadata(&bomb_path).unwrap().len() < 500_000,
        "compressed bomb fixture should be small on disk"
    );
    let bomb_res = pptx_read(dir.path(), None, &json!({"path": "bomb.pptx"}));
    let bomb_err = bomb_res["error"]
        .as_str()
        .expect("zip bomb must be rejected by cumulative decompression budget");
    assert!(
        bomb_err.contains("uncompressed size limit") || bomb_err.contains("exceeds"),
        "unexpected error: {bomb_err}"
    );

    // 4. Oversized file (> MAX_DOCUMENT_BYTES) rejected via metadata before reading into RAM.
    let huge_path = dir.path().join("huge.docx");
    let huge_file = fs::File::create(&huge_path).unwrap();
    huge_file.set_len(MAX_DOCUMENT_BYTES + 1024).unwrap();
    drop(huge_file);
    let huge_res = docx_read(dir.path(), None, &json!({"path": "huge.docx"}));
    assert!(
        huge_res["error"]
            .as_str()
            .is_some_and(|e| e.contains("exceeds maximum size")),
        "expected size error, got: {huge_res}"
    );
}

/// A PNG of the given size; only its header matters here.
fn png(width: u32, height: u32) -> Vec<u8> {
    let mut data = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
    data.extend(width.to_be_bytes());
    data.extend(height.to_be_bytes());
    data.extend([8, 2, 0, 0, 0]);
    data
}

fn docx_part(path: &Path, name: &str) -> String {
    let data = fs::read(path).unwrap();
    let zip = ZipArchive::from_bytes(&data, "DOCX").unwrap();
    String::from_utf8(zip.read_entry(name).unwrap()).unwrap()
}

#[test]
fn docx_write_embeds_pictures_from_blocks_and_markdown() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("wide.png"), png(1920, 1080)).unwrap();
    fs::write(root.join("phone.png"), png(1000, 2000)).unwrap();
    fs::write(root.join("кадр (1).png"), png(100, 50)).unwrap();
    // An APP0 segment first, then the frame header: 300 high, 200 wide. The name is misleading.
    let jpeg = b"\xff\xd8\xff\xe0\x00\x04\x00\x00\xff\xc2\x00\x11\x08\x01\x2c\x00\xc8\x03";
    fs::write(root.join("photo.png"), jpeg).unwrap();

    let res = docx_write(
        root,
        None,
        &json!({
            "path": "out.docx",
            "blocks": [
                {"type": "image", "path": "wide.png", "caption": "Экран <1> & меню"},
                {"type": "image", "path": "photo.png", "alt": "Фото \"А\"", "width_cm": 2, "align": "left"},
                {"type": "image", "path": "phone.png"},
                {"type": "image", "path": "phone.png", "width_cm": 100},
                "Текст\n![Второй кадр](кадр (1).png)\n![](wide.png \"title\")\n![сайт](https://example.com/a.png)"
            ]
        }),
    );
    assert_eq!(res["status"], "ok", "{res}");
    assert_eq!(res["images_written"], 6);

    let out = root.join("out.docx");
    assert_all_xml_parts_well_formed(&out, "DOCX");
    let document = docx_part(&out, "word/document.xml");
    // Scaled to the text width in proportion, natural size, and the requested width.
    assert_eq!(
        document
            .matches(r#"<wp:extent cx="5731510" cy="3223974"/>"#)
            .count(),
        2
    );
    assert!(document.contains(r#"<wp:extent cx="952500" cy="476250"/>"#));
    assert!(document.contains(r#"<wp:extent cx="720000" cy="1080000"/>"#));
    // A tall picture: 12 cm by default, the page height when a large width is requested.
    assert!(document.contains(r#"<wp:extent cx="2160000" cy="4320000"/>"#));
    assert!(document.contains(r#"<wp:extent cx="3950000" cy="7900000"/>"#));
    assert!(document.contains(r#"descr="Экран &lt;1&gt; &amp; меню""#));
    assert!(document.contains(r#"descr="Фото &quot;А&quot;""#));
    assert_eq!(document.matches(r#"w:val="Caption""#).count(), 2);
    assert!(document.contains("сайт") && !document.contains("example.com"));

    let rels = docx_part(&out, "word/_rels/document.xml.rels");
    assert_eq!(rels.matches("relationships/image").count(), 4, "{rels}");
    assert!(rels.contains("media/image2.jpeg"));
    let types = docx_part(&out, "[Content_Types].xml");
    assert!(types.contains("image/png") && types.contains("image/jpeg"));
    assert!(!types.contains("image/gif"));
    let data = fs::read(&out).unwrap();
    let zip = ZipArchive::from_bytes(&data, "DOCX").unwrap();
    assert_eq!(zip.read_entry("word/media/image2.jpeg").unwrap(), jpeg);

    let text = docx_read(root, None, &json!({"path": "out.docx"}));
    assert!(
        text["paragraphs"].to_string().contains("Второй кадр"),
        "{text}"
    );
}

#[test]
fn docx_write_refuses_bad_pictures_and_keeps_the_old_document() {
    let outer = tempfile::tempdir().unwrap();
    let (root, profile) = (outer.path().join("work"), outer.path().join("profile"));
    let cache = profile.join("cache/images");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&cache).unwrap();
    fs::write(outer.path().join("secret.png"), png(1, 1)).unwrap();
    fs::write(profile.join("private.png"), png(1, 1)).unwrap();
    fs::write(cache.join("page.png"), png(10, 10)).unwrap();
    fs::write(root.join("a.webp"), b"RIFF\0\0\0\0WEBPVP8 ").unwrap();
    fs::write(root.join("cut.png"), b"\x89PNG\r\n\x1a\n").unwrap();
    fs::write(root.join("cut.jpg"), b"\xff\xd8\xff\xe0\xff\xff").unwrap();
    fs::write(root.join("empty.png"), png(0, 5)).unwrap();
    fs::write(root.join("out.docx"), b"OLD").unwrap();

    let write = |path: &str| {
        let blocks = json!([{"type": "image", "path": path}]);
        let args = json!({"path": "out.docx", "blocks": blocks});
        docx_write(&root, Some(&profile), &args)
    };
    let private = profile.join("private.png");
    for (path, reason) in [
        ("missing.png", "not found"),
        ("../secret.png", "workspace"),
        (private.to_str().unwrap(), "workspace"),
        ("a.webp", "PNG, JPEG or GIF"),
        ("cut.png", "damaged"),
        ("cut.jpg", "damaged"),
        ("empty.png", "damaged"),
        ("", "requires 'path'"),
    ] {
        let error = write(path)["error"].to_string();
        assert!(error.contains(reason), "{path}: {error}");
    }
    assert_eq!(fs::read(root.join("out.docx")).unwrap(), b"OLD");

    // `pdf_extract_images` saves pages there.
    let cached = cache.join("page.png");
    assert_eq!(write(cached.to_str().unwrap())["images_written"], 1);
}

const EDITED: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="w" xmlns:r="r" xmlns:mc="mc" xmlns:wp="wp"><w:body><!-- <w:p> -->
<w:p w:rsidR="1"><w:pPr><w:pStyle w:val="Heading1"/></w:pPr><w:bookmarkStart w:id="0" w:name="a"/><w:r><w:rPr><w:lang w:val="ru-RU"/></w:rPr><w:t>Отчёт &amp; </w:t></w:r><w:proofErr w:type="spellStart"/><w:r><w:t>план</w:t></w:r><w:r><w:rPr><w:b/></w:rPr><w:t xml:space="preserve"> </w:t></w:r><w:r><w:rPr><w:b/></w:rPr><w:t>2025</w:t></w:r><w:bookmarkEnd w:id="0"/></w:p>
<w:p><w:r><w:t xml:space="preserve">См. </w:t></w:r><w:hyperlink r:id="rId5"><w:r><w:rPr><w:rStyle w:val="Hyperlink"/></w:rPr><w:t>сайт</w:t></w:r></w:hyperlink><w:r><w:footnoteReference w:id="2"/></w:r><w:r><w:t xml:space="preserve"> на странице </w:t></w:r><w:r><w:fldChar w:fldCharType="begin"/></w:r><w:r><w:instrText> PAGE </w:instrText></w:r><w:r><w:fldChar w:fldCharType="separate"/></w:r><w:r><w:t>7</w:t></w:r><w:r><w:fldChar w:fldCharType="end"/></w:r><w:r><w:t>.</w:t></w:r></w:p>
<w:tbl><w:tr><w:tc><w:p><w:r><w:t>{{им</w:t></w:r><w:r><w:rPr><w:i/></w:rPr><w:t>я}}</w:t></w:r><w:r><w:tab/><w:t>{{имя}}</w:t></w:r></w:p></w:tc><w:tc><w:p/></w:tc></w:tr></w:tbl>
<w:p><w:r><mc:AlternateContent><mc:Choice><w:drawing><wp:anchor><w:txbxContent><w:p><w:r><w:t>Врезка</w:t></w:r></w:p></w:txbxContent></wp:anchor></w:drawing></mc:Choice><mc:Fallback><w:pict><w:txbxContent><w:p><w:r><w:t>Врезка</w:t></w:r></w:p></w:txbxContent></w:pict></mc:Fallback></mc:AlternateContent></w:r><w:r><w:t>Рядом с врезкой</w:t></w:r></w:p>
<w:p><w:r><w:t>Не трогать</w:t></w:r><w:del w:id="9"><w:r><w:delText>старое</w:delText></w:r></w:del></w:p>
<w:sectPr/></w:body></w:document>"#;

fn docx_with(dir: &Path, name: &str, document: &str) {
    let header = r#"<w:hdr xmlns:w="w"><w:p><w:r><w:t>Шапка</w:t></w:r></w:p></w:hdr>"#;
    let entries: [(&str, &[u8]); 4] = [
        ("[Content_Types].xml", b"<Types/>"),
        ("word/document.xml", document.as_bytes()),
        ("word/header1.xml", header.as_bytes()),
        ("word/media/image1.png", b"\x89PNG not really"),
    ];
    write_zip_entries(&dir.join(name), &entries).unwrap();
}

fn part(path: &Path, name: &str) -> String {
    let data = fs::read(path).unwrap();
    let zip = ZipArchive::from_bytes(&data, "DOCX").unwrap();
    String::from_utf8(zip.read_entry(name).unwrap()).unwrap()
}

#[test]
fn docx_edit_changes_text_and_keeps_the_rest() {
    let dir = tempfile::tempdir().unwrap();
    docx_with(dir.path(), "in.docx", EDITED);
    let read = |name: &str| docx_read(dir.path(), None, &json!({"path": name, "segments": true}));
    let listed = read("in.docx");
    let segments = listed["segments"].as_array().unwrap();
    let texts: Vec<_> = segments
        .iter()
        .map(|s| s["text"].as_str().unwrap())
        .collect();
    assert_eq!(
        texts,
        [
            "Отчёт & план <1>2025</1>",
            "См. <1>сайт</1><2/> на странице <3/>.",
            "{{им<1>я}}\t</1>{{имя}}",
            "Рядом с врезкой",
            "Врезка",
            "Не трогать",
            "Шапка",
        ],
        "{listed}"
    );
    assert_eq!(segments[0]["style"], "Heading1");
    assert_eq!(segments[0]["marks"], json!({"1": "bold"}));
    let kinds = json!({"1": "link", "2": "footnote", "3": "field"});
    assert_eq!(segments[1]["marks"], kinds);
    assert_eq!(segments[2]["where"], "table");
    assert_eq!(segments[4]["where"], "text box");
    assert_eq!(segments[6]["where"], "header");

    let edited = docx_edit(
        dir.path(),
        None,
        &json!({"path": "in.docx", "out_path": "out/new.docx",
            "replace": {"0": "<1>2025</1> report & <plan>\nline", "1": "On page <3/>, see <1>the site</1><2/>.",
                "4": "Box", "6": "Header"},
            "find_replace": {"{{имя}}": "Анна", "нет такого": "x"}}),
    );
    assert_eq!(edited["status"], "ok", "{edited}");
    assert_eq!(edited["segments_changed"], 5, "{edited}");
    assert_eq!(edited["replacements"], 2);
    assert_eq!(edited["not_found"], json!(["нет такого"]));
    let out = dir.path().join("out/new.docx");
    assert_all_xml_parts_well_formed(&out, "DOCX");
    let xml = part(&out, "word/document.xml");
    for expected in [
        r#"<w:pPr><w:pStyle w:val="Heading1"/></w:pPr><w:bookmarkStart w:id="0" w:name="a"/><w:r><w:rPr><w:b/></w:rPr><w:t xml:space="preserve">2025</w:t></w:r>"#,
        r#"<w:t xml:space="preserve"> report &amp; &lt;plan&gt;</w:t><w:br/>"#,
        r#"<w:hyperlink r:id="rId5"><w:r><w:rPr><w:rStyle w:val="Hyperlink"/></w:rPr><w:t xml:space="preserve">the site</w:t></w:r></w:hyperlink><w:r><w:footnoteReference w:id="2"/></w:r>"#,
        r#"<w:t>7</w:t></w:r><w:r><w:fldChar w:fldCharType="end"/></w:r><w:r><w:t xml:space="preserve">, see </w:t>"#,
        r#"<w:tc><w:p><w:r><w:t xml:space="preserve">Анна</w:t></w:r><w:r><w:rPr><w:i/></w:rPr><w:tab/></w:r><w:r><w:t xml:space="preserve">Анна</w:t></w:r></w:p></w:tc><w:tc><w:p/></w:tc>"#,
        r#"<w:p><w:r><w:t>Не трогать</w:t></w:r><w:del w:id="9">"#,
        "<!-- <w:p> -->",
    ] {
        assert!(xml.contains(expected), "{expected}\n{xml}");
    }
    assert_eq!(xml.matches(">Box</w:t>").count(), 2, "{xml}");
    assert_eq!(xml.matches("bookmarkEnd").count(), 1);
    assert!(part(&out, "word/header1.xml").contains(">Header</w:t>"));
    let original = fs::read(dir.path().join("in.docx")).unwrap();
    let (old, new) = (original, fs::read(&out).unwrap());
    let image = |data: &[u8]| {
        let zip = ZipArchive::from_bytes(data, "DOCX").unwrap();
        zip.read_entry("word/media/image1.png").unwrap()
    };
    assert_eq!(image(&old), image(&new));

    // Writing every text back unchanged gives the same texts, marks included.
    let same: serde_json::Map<_, _> = segments
        .iter()
        .map(|s| (s["id"].to_string(), s["text"].clone()))
        .collect();
    let args = json!({"path": "in.docx", "out_path": "same.docx", "replace": same});
    let edited = docx_edit(dir.path(), None, &args);
    assert_eq!(edited["segments_changed"], 7, "{edited}");
    assert!(edited.get("warnings").is_none(), "{edited}");
    assert_eq!(read("same.docx")["segments"], listed["segments"]);
}

#[test]
fn docx_edit_refuses_wrong_marks_and_never_loses_objects() {
    let dir = tempfile::tempdir().unwrap();
    docx_with(dir.path(), "in.docx", EDITED);
    let edit = |replace: serde_json::Value| {
        let args = json!({"path": "in.docx", "out_path": "new.docx", "replace": replace});
        docx_edit(dir.path(), None, &args)
    };
    for (text, reason) in [
        ("a <7>b</7>", "no mark <7>"),
        ("a <1>b", "not closed"),
        ("a</1>", "not open"),
        ("a <1/>", "needs text"),
    ] {
        let error = edit(json!({"0": text}))["error"].to_string();
        assert!(
            error.contains("segment 0") && error.contains(reason),
            "{error}"
        );
    }
    let error = edit(json!({"99": "x"}))["error"].to_string();
    assert!(error.contains("no segment 99"), "{error}");
    assert!(!dir.path().join("new.docx").exists());

    let edited = edit(json!([{"id": 1, "text": "Коротко"}]));
    assert_eq!(edited["warnings"].as_array().unwrap().len(), 1, "{edited}");
    let xml = part(&dir.path().join("new.docx"), "word/document.xml");
    assert!(xml.contains("footnoteReference") && xml.contains(" PAGE "));

    let args = json!({"path": "in.docx", "out_path": "../x.docx", "find_replace": {"a": "b"}});
    assert_eq!(docx_edit(dir.path(), None, &args)["status"], "error");
}
