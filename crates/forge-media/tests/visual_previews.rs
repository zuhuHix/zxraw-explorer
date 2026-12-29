//! Integration tests for visual document/vector/package thumbnail renderers (PDF, HTML,
//! SVG, ICO, Office, EPUB, APK, PSD), disk-cache round trips, safety limits, and
//! online-only cloud placeholder refusal.

use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};

use forge_jobs::CancelToken;
use forge_media::{
    DecodeLimits, MediaError, RequestStatus, ThumbConfig, ThumbImage, ThumbRequest,
    ThumbnailService, generate_thumbnail,
};
use image::{ImageEncoder, RgbaImage};
use zip::write::SimpleFileOptions;

fn encode_png(w: u32, h: u32, rgba: [u8; 4]) -> Vec<u8> {
    let img = RgbaImage::from_pixel(w, h, image::Rgba(rgba));
    let mut out = Vec::new();
    let enc = image::codecs::png::PngEncoder::new(&mut out);
    enc.write_image(img.as_raw(), w, h, image::ExtendedColorType::Rgba8)
        .unwrap();
    out
}

fn encode_jpeg(w: u32, h: u32, rgb: [u8; 3]) -> Vec<u8> {
    let img = image::RgbImage::from_pixel(w, h, image::Rgb(rgb));
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 85)
        .encode(img.as_raw(), w, h, image::ExtendedColorType::Rgb8)
        .unwrap();
    out
}

fn write_zip(path: &Path, entries: &[(&str, &[u8])]) {
    let f = std::fs::File::create(path).unwrap();
    let mut z = zip::ZipWriter::new(f);
    let opts = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    for (name, data) in entries {
        z.start_file(*name, opts).unwrap();
        z.write_all(data).unwrap();
    }
    z.finish().unwrap();
}

/// Builds a valid minimal PDF 1.4 document with proper xref table, `/Title`, and visible
/// dark content painted on page 1.
fn build_minimal_pdf(title: &str, body: &str) -> Vec<u8> {
    let stream = format!(
        "0.12 0.35 0.72 rg 40 720 515 70 re f\n\
         0.1 0.1 0.12 rg BT /F1 20 Tf 60 660 Td ({body}) Tj ET\n\
         0.85 0.87 0.91 rg 40 520 515 110 re f\n"
    );
    let objs = [
        "1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n".to_string(),
        "2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n".to_string(),
        "3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>\nendobj\n".to_string(),
        "4 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>\nendobj\n".to_string(),
        format!(
            "5 0 obj\n<< /Length {} >>\nstream\n{stream}endstream\nendobj\n",
            stream.len()
        ),
        format!("6 0 obj\n<< /Title ({title}) >>\nendobj\n"),
    ];

    let mut pdf = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::with_capacity(objs.len() + 1);
    offsets.push(0usize);
    for obj in &objs {
        offsets.push(pdf.len());
        pdf.extend_from_slice(obj.as_bytes());
    }
    let xref_pos = pdf.len();
    pdf.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len()).as_bytes());
    for &off in &offsets[1..] {
        pdf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    pdf.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R /Info 6 0 R >>\nstartxref\n{xref_pos}\n%%EOF\n",
            offsets.len()
        )
        .as_bytes(),
    );
    pdf
}

fn has_non_uniform_pixels(img: &ThumbImage) -> bool {
    let (px, _) = img.rgba.as_chunks::<4>();
    let Some(&first) = px.first() else {
        return false;
    };
    px.iter().any(|&p| p != first)
}

#[test]
fn pdf_thumbnail_renders_portrait_non_blank_and_handles_corrupt_and_cancel() {
    let dir = tempfile::tempdir().unwrap();
    let pdf_path = dir.path().join("report.pdf");
    std::fs::write(&pdf_path, build_minimal_pdf("Annual Report", "ZXraw Visual Preview")).unwrap();

    let t0 = Instant::now();
    let thumb = generate_thumbnail(&pdf_path, 256, &DecodeLimits::default(), None, 0, None).unwrap();
    assert!(t0.elapsed() < Duration::from_secs(5), "PDF render took {:?}", t0.elapsed());
    assert_eq!(thumb.height, 256);
    assert!(
        (170..=196).contains(&thumb.width),
        "expected A4 portrait aspect ratio, got {}x{}",
        thumb.width,
        thumb.height
    );
    assert!(has_non_uniform_pixels(&thumb));

    // Malformed PDF fails cleanly without panicking.
    let bad = dir.path().join("broken.pdf");
    std::fs::write(&bad, b"this is definitely not a pdf").unwrap();
    assert!(matches!(
        generate_thumbnail(&bad, 256, &DecodeLimits::default(), None, 0, None),
        Err(MediaError::Corrupt(_))
    ));

    // Pre-cancelled token aborts immediately.
    let cancel = CancelToken::new();
    cancel.cancel();
    assert!(matches!(
        generate_thumbnail(&pdf_path, 256, &DecodeLimits::default(), None, 0, Some(&cancel)),
        Err(MediaError::Cancelled)
    ));
}

#[test]
fn html_thumbnail_renders_light_dark_3d_and_blocks_path_traversal() {
    let dir = tempfile::tempdir().unwrap();
    let sub = dir.path().join("site");
    std::fs::create_dir_all(&sub).unwrap();

    // Parent secret image (bright magenta) that a hostile HTML page tries to reference via `..`.
    let secret = dir.path().join("secret.png");
    std::fs::write(&secret, encode_png(128, 128, [255, 0, 255, 255])).unwrap();

    // Local relative image inside the same folder (teal).
    let local = sub.join("banner.png");
    std::fs::write(&local, encode_png(120, 60, [20, 160, 150, 255])).unwrap();

    // 1. Light page with style, header, heading, table, inline SVG, and traversal attempt.
    let page = sub.join("index.html");
    std::fs::write(
        &page,
        r#"<!doctype html>
<html>
<head>
  <title>Quarterly Dashboard</title>
  <style>
    body { background: #ffffff; color: #1a1d24; }
    header { background: #1e3a8a; color: #ffffff; }
  </style>
</head>
<body>
  <header>ZXraw <a href="\#">Overview</a> <a href="\#">Files</a></header>
  <h1>Quarterly Overview</h1>
  <p>Offline visual preview rendered safely in pure Rust without network or JS.</p>
  <img src="../secret.png" />
  <img src="banner.png" />
  <table>
    <tr><th>Metric</th><th>Value</th></tr>
    <tr><td>Thumbnails</td><td>24,000</td></tr>
  </table>
</body>
</html>"#,
    )
    .unwrap();

    let t0 = Instant::now();
    let thumb = generate_thumbnail(&page, 256, &DecodeLimits::default(), None, 0, None).unwrap();
    assert!(t0.elapsed() < Duration::from_secs(2));
    assert_eq!((thumb.width, thumb.height), (256, 192));
    assert!(has_non_uniform_pixels(&thumb));
    // Verify the parent-directory magenta image was NOT loaded.
    let (px, _) = thumb.rgba.as_chunks::<4>();
    assert!(
        !px.iter().any(|p| p[0] > 235 && p[1] < 20 && p[2] > 235),
        "path traversal image leaked into HTML preview!"
    );

    // 2. Dark theme + 3D Three.js canvas page.
    let webgl = sub.join("scene3d.html");
    std::fs::write(
        &webgl,
        r#"<!doctype html>
<html>
<head><title>Solar 3D Layout</title>
<style>body { background-color: #0f1218; color: #e8edf5; }</style>
</head>
<body>
<canvas id="solar-scene"></canvas>
<script>const r = new THREE.WebGLRenderer();</script>
</body>
</html>"#,
    )
    .unwrap();
    let thumb3d = generate_thumbnail(&webgl, 256, &DecodeLimits::default(), None, 0, None).unwrap();
    assert_eq!((thumb3d.width, thumb3d.height), (256, 192));
    assert!(has_non_uniform_pixels(&thumb3d));
    // Corner pixel should be dark (respecting dark theme).
    assert!(thumb3d.rgba[4] < 60 && thumb3d.rgba[5] < 60 && thumb3d.rgba[6] < 70);

    // 3. Huge HTML (> 2.5 MiB) is capped and still completes fast.
    let huge = sub.join("huge.html");
    let mut big = String::from("<html><head><title>Huge</title></head><body><h1>Big</h1><p>");
    big.push_str(&"hello world ".repeat(240_000));
    big.push_str("</p></body></html>");
    std::fs::write(&huge, big).unwrap();
    let t1 = Instant::now();
    let big_thumb = generate_thumbnail(&huge, 256, &DecodeLimits::default(), None, 0, None).unwrap();
    assert!(t1.elapsed() < Duration::from_secs(2));
    assert_eq!((big_thumb.width, big_thumb.height), (256, 192));

    // 4. Binary garbage with `.html` extension is rejected.
    let bin_html = sub.join("binary.html");
    std::fs::write(&bin_html, [0u8, 1, 2, 0, 255, 0, 128]).unwrap();
    assert!(matches!(
        generate_thumbnail(&bin_html, 128, &DecodeLimits::default(), None, 0, None),
        Err(MediaError::Corrupt(_))
    ));
}

#[test]
fn svg_ico_and_psd_thumbnails_render_accurately() {
    let dir = tempfile::tempdir().unwrap();

    // 1. SVG with 2:1 aspect ratio.
    let svg = dir.path().join("badge.svg");
    std::fs::write(
        &svg,
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 200 100" width="200" height="100">
  <rect x="4" y="4" width="192" height="92" rx="12" fill="#2563eb"/>
  <circle cx="60" cy="50" r="28" fill="#ffffff"/>
  <polygon points="120,25 170,50 120,75" fill="#fbbf24"/>
</svg>"##,
    )
    .unwrap();
    let svg_thumb = generate_thumbnail(&svg, 256, &DecodeLimits::default(), None, 0, None).unwrap();
    assert_eq!((svg_thumb.width, svg_thumb.height), (256, 128));
    assert!(has_non_uniform_pixels(&svg_thumb));

    // 2. Multi-entry ICO (16x16 red + 64x64 blue PNG frames) picks the 64x64 blue frame.
    let ico = dir.path().join("app.ico");
    let small_png = encode_png(16, 16, [220, 30, 30, 255]);
    let big_png = encode_png(64, 64, [30, 90, 230, 255]);
    let off1 = 6u32 + 32;
    let off2 = off1 + small_png.len() as u32;
    let mut ico_bytes = Vec::new();
    ico_bytes.extend_from_slice(&[0, 0, 1, 0, 2, 0]); // ICONDIR (2 entries)
    // Entry 1: 16x16
    ico_bytes.extend_from_slice(&[16, 16, 0, 0, 1, 0, 32, 0]);
    ico_bytes.extend_from_slice(&(small_png.len() as u32).to_le_bytes());
    ico_bytes.extend_from_slice(&off1.to_le_bytes());
    // Entry 2: 64x64
    ico_bytes.extend_from_slice(&[64, 64, 0, 0, 1, 0, 32, 0]);
    ico_bytes.extend_from_slice(&(big_png.len() as u32).to_le_bytes());
    ico_bytes.extend_from_slice(&off2.to_le_bytes());
    ico_bytes.extend_from_slice(&small_png);
    ico_bytes.extend_from_slice(&big_png);
    std::fs::write(&ico, ico_bytes).unwrap();

    let ico_thumb = generate_thumbnail(&ico, 256, &DecodeLimits::default(), None, 0, None).unwrap();
    assert_eq!((ico_thumb.width, ico_thumb.height), (64, 64));
    assert!(ico_thumb.rgba[2] > 200 && ico_thumb.rgba[0] < 60, "expected blue 64x64 frame");

    // 3. Synthetic PSD with 8BIM resource ID 1036 embedded JPEG thumbnail.
    let psd = dir.path().join("poster.psd");
    let emb_jpg = encode_jpeg(96, 64, [45, 175, 95]);
    let mut res_data = Vec::new();
    res_data.extend_from_slice(&1u32.to_be_bytes()); // kJpegRGB
    res_data.extend_from_slice(&96u32.to_be_bytes());
    res_data.extend_from_slice(&64u32.to_be_bytes());
    res_data.extend_from_slice(&(96u32 * 3).to_be_bytes());
    res_data.extend_from_slice(&(96u32 * 64 * 3).to_be_bytes());
    res_data.extend_from_slice(&(emb_jpg.len() as u32).to_be_bytes());
    res_data.extend_from_slice(&24u16.to_be_bytes());
    res_data.extend_from_slice(&1u16.to_be_bytes());
    res_data.extend_from_slice(&emb_jpg);

    let mut res_block = Vec::new();
    res_block.extend_from_slice(b"8BIM");
    res_block.extend_from_slice(&1036u16.to_be_bytes());
    res_block.extend_from_slice(&[0u8, 0u8]); // empty Pascal string (padded to 2 bytes)
    res_block.extend_from_slice(&(res_data.len() as u32).to_be_bytes());
    res_block.extend_from_slice(&res_data);
    if res_block.len() % 2 == 1 {
        res_block.push(0);
    }

    let mut psd_bytes = Vec::new();
    psd_bytes.extend_from_slice(b"8BPS");
    psd_bytes.extend_from_slice(&1u16.to_be_bytes()); // version 1
    psd_bytes.extend_from_slice(&[0u8; 6]); // reserved
    psd_bytes.extend_from_slice(&3u16.to_be_bytes()); // channels
    psd_bytes.extend_from_slice(&64u32.to_be_bytes()); // height
    psd_bytes.extend_from_slice(&96u32.to_be_bytes()); // width
    psd_bytes.extend_from_slice(&8u16.to_be_bytes()); // depth
    psd_bytes.extend_from_slice(&3u16.to_be_bytes()); // RGB mode
    psd_bytes.extend_from_slice(&0u32.to_be_bytes()); // Color Mode Data length
    psd_bytes.extend_from_slice(&(res_block.len() as u32).to_be_bytes());
    psd_bytes.extend_from_slice(&res_block);
    std::fs::write(&psd, psd_bytes).unwrap();

    let psd_thumb = generate_thumbnail(&psd, 256, &DecodeLimits::default(), None, 0, None).unwrap();
    assert_eq!((psd_thumb.width, psd_thumb.height), (96, 64));
    assert!(psd_thumb.rgba[1] > 150 && psd_thumb.rgba[0] < 80);
}

#[test]
fn office_epub_and_apk_thumbnails_render_and_reject_corrupt_zip() {
    let dir = tempfile::tempdir().unwrap();

    // 1. XLSX without embedded thumbnail -> renders miniature spreadsheet grid.
    let xlsx = dir.path().join("budget.xlsx");
    write_zip(
        &xlsx,
        &[
            (
                "xl/sharedStrings.xml",
                br#"<?xml version="1.0"?><sst><si><t>Category</t></si><si><t>Q1</t></si><si><t>Solar PV</t></si></sst>"#,
            ),
            (
                "xl/worksheets/sheet1.xml",
                br#"<?xml version="1.0"?><worksheet><sheetData>
                <row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1" t="s"><v>1</v></c></row>
                <row r="2"><c r="A2" t="s"><v>2</v></c><c r="B2"><v>14500</v></c></row>
                </sheetData></worksheet>"#,
            ),
        ],
    );
    let xlsx_thumb = generate_thumbnail(&xlsx, 256, &DecodeLimits::default(), None, 0, None).unwrap();
    assert_eq!((xlsx_thumb.width, xlsx_thumb.height), (256, 192));
    assert!(has_non_uniform_pixels(&xlsx_thumb));

    // 2. DOCX with document.xml text -> renders portrait miniature page.
    let docx = dir.path().join("proposal.docx");
    write_zip(
        &docx,
        &[(
            "word/document.xml",
            br#"<?xml version="1.0"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
            <w:body>
              <w:p><w:r><w:t>Project Proposal</w:t></w:r></w:p>
              <w:p><w:r><w:t>Executive summary of the solar layout installation.</w:t></w:r></w:p>
            </w:body></w:document>"#,
        )],
    );
    let docx_thumb = generate_thumbnail(&docx, 256, &DecodeLimits::default(), None, 0, None).unwrap();
    assert_eq!(docx_thumb.height, 256);
    assert!(docx_thumb.width < docx_thumb.height);
    assert!(has_non_uniform_pixels(&docx_thumb));

    // 3. PPTX with embedded docProps/thumbnail.png -> decodes directly.
    let pptx = dir.path().join("deck.pptx");
    let thumb_png = encode_png(160, 90, [210, 90, 40, 255]);
    write_zip(&pptx, &[("docProps/thumbnail.png", &thumb_png)]);
    let pptx_thumb = generate_thumbnail(&pptx, 256, &DecodeLimits::default(), None, 0, None).unwrap();
    assert_eq!((pptx_thumb.width, pptx_thumb.height), (160, 90));

    // 4. EPUB with OPF cover metadata -> extracts cover image.
    let epub = dir.path().join("handbook.epub");
    let cover_png = encode_png(120, 180, [80, 60, 150, 255]);
    write_zip(
        &epub,
        &[
            (
                "META-INF/container.xml",
                br#"<?xml version="1.0"?><container><rootfiles><rootfile full-path="OEBPS/content.opf"/></rootfiles></container>"#,
            ),
            (
                "OEBPS/content.opf",
                br#"<?xml version="1.0"?><package><metadata><dc:title>Handbook</dc:title><meta name="cover" content="cov"/></metadata>
                <manifest><item id="cov" href="images/cover.png" media-type="image/png"/></manifest></package>"#,
            ),
            ("OEBPS/images/cover.png", &cover_png),
        ],
    );
    let epub_thumb = generate_thumbnail(&epub, 256, &DecodeLimits::default(), None, 0, None).unwrap();
    assert_eq!((epub_thumb.width, epub_thumb.height), (120, 180));

    // 5. APK with mdpi (red) and xxxhdpi (green) launcher icons -> selects xxxhdpi green.
    let apk = dir.path().join("release.apk");
    let mdpi = encode_png(48, 48, [220, 40, 40, 255]);
    let xxxhdpi = encode_png(192, 192, [40, 190, 90, 255]);
    write_zip(
        &apk,
        &[
            ("res/mipmap-mdpi/ic_launcher.png", &mdpi),
            ("res/mipmap-xxxhdpi/ic_launcher.png", &xxxhdpi),
        ],
    );
    let apk_thumb = generate_thumbnail(&apk, 256, &DecodeLimits::default(), None, 0, None).unwrap();
    assert_eq!((apk_thumb.width, apk_thumb.height), (192, 192));
    assert!(apk_thumb.rgba[1] > 170 && apk_thumb.rgba[0] < 60);

    // 6. Corrupt ZIP fails cleanly.
    let corrupt_docx = dir.path().join("corrupt.docx");
    std::fs::write(&corrupt_docx, b"PK\x03\x04corrupted_garbage").unwrap();
    assert!(matches!(
        generate_thumbnail(&corrupt_docx, 256, &DecodeLimits::default(), None, 0, None),
        Err(MediaError::Corrupt(_))
    ));
}

#[test]
fn visual_previews_use_disk_cache_and_refuse_online_only_cloud_files() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("thumb-cache");

    let pdf = dir.path().join("a.pdf");
    std::fs::write(&pdf, build_minimal_pdf("Cached PDF", "Disk cache test")).unwrap();
    let html = dir.path().join("b.html");
    std::fs::write(&html, "<html><head><title>Cached HTML</title></head><body><h1>Hi</h1></body></html>").unwrap();
    let svg = dir.path().join("c.svg");
    std::fs::write(
        &svg,
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64"><rect width="64" height="64" fill="#16a34a"/></svg>"##,
    )
    .unwrap();
    let xlsx = dir.path().join("d.xlsx");
    write_zip(
        &xlsx,
        &[(
            "xl/worksheets/sheet1.xml",
            br#"<worksheet><sheetData><row r="1"><c r="A1"><v>42</v></c></row></sheetData></worksheet>"#,
        )],
    );
    let apk = dir.path().join("e.apk");
    write_zip(&apk, &[("res/mipmap-xxhdpi/ic_launcher.png", &encode_png(96, 96, [60, 130, 220, 255]))]);

    let files = [pdf.clone(), html.clone(), svg.clone(), xlsx.clone(), apk.clone()];

    // Pass 1: cold generation into disk cache.
    let svc1 = ThumbnailService::new(ThumbConfig {
        cache_dir: Some(cache.clone()),
        ..Default::default()
    });
    for p in &files {
        assert_eq!(svc1.request(ThumbRequest::new(p, 256)), RequestStatus::Queued);
    }
    for _ in 0..files.len() {
        let r = svc1.results().recv_timeout(Duration::from_secs(10)).unwrap();
        let img = r.image.unwrap();
        assert!(img.width > 0 && img.height > 0);
    }
    let st1 = svc1.stats();
    assert_eq!(st1.generated, files.len() as u64);
    assert_eq!(st1.errors, 0);

    // Pass 2: brand new ThumbnailService hits the BLAKE3 disk cache for every visual file.
    let svc2 = ThumbnailService::new(ThumbConfig {
        cache_dir: Some(cache),
        ..Default::default()
    });
    for p in &files {
        assert_eq!(svc2.request(ThumbRequest::new(p, 256)), RequestStatus::Queued);
    }
    for _ in 0..files.len() {
        let r = svc2.results().recv_timeout(Duration::from_secs(10)).unwrap();
        r.image.unwrap();
    }
    let st2 = svc2.stats();
    assert_eq!(st2.disk_hits, files.len() as u64);
    assert_eq!(st2.generated, 0);

    // Online-only cloud placeholder refusal across visual preview formats.
    for p in &files {
        forge_core::cloud::simulate_online_only(p);
        let res = generate_thumbnail(p, 256, &DecodeLimits::default(), None, 0, None);
        forge_core::cloud::clear_simulated_online_only(p);
        assert!(
            matches!(res, Err(MediaError::OnlineOnly)),
            "expected OnlineOnly for {}, got {res:?}",
            p.display()
        );
    }
}
