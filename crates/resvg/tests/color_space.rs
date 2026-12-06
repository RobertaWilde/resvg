// Copyright 2026 the Resvg Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Acceptance tests for explicit color-space conversion, declarations, out-of-gamut
//! handling and alpha premultiplication.
//!
//! The four required boundaries are covered one test each:
//! - `boundary_undeclared_color_space`
//! - `boundary_out_of_gamut_color`
//! - `boundary_grayscale`
//! - `boundary_alpha_premultiplication`
//!
//! `convert_100k_primitives_under_50_ms` enforces the performance budget.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use resvg::colorspace::{
    ColorConversionRecord, ColorSpace, DocumentColorSpace, GamutPolicy, Rgba8, declaration_from_svg,
};
use resvg::{ColorSettings, render, render_with_color_management, tiny_skia, usvg};

fn p3_to_srgb_settings() -> ColorSettings {
    ColorSettings::new(ColorSpace::Srgb)
        .with_source(DocumentColorSpace::Declared(ColorSpace::DisplayP3))
}

fn srgb_to_p3_settings() -> ColorSettings {
    ColorSettings::new(ColorSpace::DisplayP3)
}

// ---------------------------------------------------------------------------
// Boundary 1: undeclared color space
// ---------------------------------------------------------------------------

#[test]
fn boundary_undeclared_color_space_defaults_to_srgb() {
    // A document without any declaration: the settings carry Undeclared.
    let settings = ColorSettings::default();
    assert_eq!(settings.source, DocumentColorSpace::Undeclared);
    assert_eq!(settings.target, ColorSpace::Srgb);

    let record = settings.convert(Rgba8::rgb(255, 0, 0));

    // The record must spell out the five contract fields and the implicit fallback.
    assert_eq!(record.color, Rgba8::rgb(255, 0, 0));
    assert_eq!(record.source_space, ColorSpace::Srgb);
    assert!(
        !record.declared,
        "missing declaration must be recorded as implicit"
    );
    assert_eq!(record.target_space, ColorSpace::Srgb);
    assert_eq!(record.result, Rgba8::rgb(255, 0, 0));
    assert!(!record.out_of_gamut);

    // The SVG declaration reader mirrors the same rule for real documents.
    let plain = r#"<svg xmlns="http://www.w3.org/2000/svg"><rect width="1" height="1"/></svg>"#;
    assert_eq!(
        declaration_from_svg(plain).unwrap(),
        DocumentColorSpace::Undeclared,
    );

    let declared_p3 = r#"<svg xmlns="http://www.w3.org/2000/svg" color-space="display-p3"/>"#;
    assert_eq!(
        declaration_from_svg(declared_p3).unwrap(),
        DocumentColorSpace::Declared(ColorSpace::DisplayP3),
    );

    let declared_alias = r#"<svg data-color-space="P3" xmlns="http://www.w3.org/2000/svg"/>"#;
    assert_eq!(
        declaration_from_svg(declared_alias).unwrap(),
        DocumentColorSpace::Declared(ColorSpace::DisplayP3),
    );

    // An explicit but unknown declaration must be an error, never a silent guess.
    let bad = r#"<svg color-space="fantasy-rgb" xmlns="http://www.w3.org/2000/svg"/>"#;
    assert!(declaration_from_svg(bad).is_err());
}

// ---------------------------------------------------------------------------
// Boundary 2: out-of-gamut colors
// ---------------------------------------------------------------------------

#[test]
fn boundary_out_of_gamut_color_is_flagged_and_mapped() {
    let settings = p3_to_srgb_settings();

    // Display P3's red primary is more saturated than sRGB can represent.
    let red: ColorConversionRecord = settings.convert(Rgba8::rgb(255, 0, 0));
    assert!(red.declared);
    assert_eq!(red.source_space, ColorSpace::DisplayP3);
    assert_eq!(red.target_space, ColorSpace::Srgb);
    assert!(
        red.out_of_gamut,
        "P3 red converted to sRGB must be out of gamut"
    );
    // Default Clip policy maps it to the sRGB red corner.
    assert_eq!(red.result, Rgba8::rgb(255, 0, 0));

    let green = settings.convert(Rgba8::rgb(0, 255, 0));
    assert!(green.out_of_gamut);
    assert_eq!(green.result, Rgba8::rgb(0, 255, 0));

    let magenta = settings.convert(Rgba8::rgb(255, 0, 255));
    assert!(magenta.out_of_gamut);
    assert_eq!(magenta.result, Rgba8::rgb(255, 0, 255));

    // A color inside both gamuts is never flagged and passes through the matrix.
    let gray = settings.convert(Rgba8::rgb(128, 128, 128));
    assert!(!gray.out_of_gamut);

    // sRGB is a subset of Display P3: valid sRGB colors converted to P3 stay in gamut,
    // but the code values change because the primaries differ.
    let to_p3 = srgb_to_p3_settings().convert(Rgba8::rgb(255, 0, 0));
    assert!(!to_p3.out_of_gamut);
    assert_ne!(to_p3.result, Rgba8::rgb(255, 0, 0));
    // Reference values from the published sRGB->P3 matrix plus the sRGB transfer curve.
    assert!(
        (to_p3.result.r as i32 - 234).abs() <= 1,
        "r={}",
        to_p3.result.r
    );
    assert!(
        (to_p3.result.g as i32 - 51).abs() <= 1,
        "g={}",
        to_p3.result.g
    );
    assert!(
        (to_p3.result.b as i32 - 35).abs() <= 1,
        "b={}",
        to_p3.result.b
    );

    // The Compress policy still flags the color but produces a different, in-gamut result
    // instead of hard clipping the channel that exceeds the target.
    let compressed = ColorSettings::new(ColorSpace::Srgb)
        .with_source(DocumentColorSpace::Declared(ColorSpace::DisplayP3))
        .with_gamut_policy(GamutPolicy::Compress)
        .convert(Rgba8::rgb(255, 0, 0));
    assert!(compressed.out_of_gamut);
    assert_eq!(compressed.gamut_policy, GamutPolicy::Compress);
    assert_ne!(compressed.result, red.result);
    assert!(compressed.result.g > 0 && compressed.result.b > 0);

    // Every result is always a valid 8-bit RGBA color.
    for record in [red, green, magenta, to_p3, compressed] {
        let _ = record.result;
    }
}

// ---------------------------------------------------------------------------
// Boundary 3: grayscale
// ---------------------------------------------------------------------------

#[test]
fn boundary_grayscale_is_preserved_in_both_directions() {
    let levels = [0_u8, 1, 2, 17, 64, 127, 128, 200, 254, 255];

    let srgb_to_p3 = srgb_to_p3_settings();
    let p3_to_srgb = p3_to_srgb_settings();

    for level in levels {
        let gray = Rgba8::rgb(level, level, level);
        assert!(gray.is_gray());

        let forward = srgb_to_p3.convert(gray);
        assert!(!forward.out_of_gamut, "gray {level} -> P3 flagged");
        assert!(
            forward.result.is_gray(),
            "gray {level} -> P3 lost neutrality: {:?}",
            forward.result
        );
        assert_eq!(
            (forward.result.r, forward.result.g, forward.result.b),
            (level, level, level),
            "gray {level} -> P3 code values changed"
        );

        let backward = p3_to_srgb.convert(gray);
        assert!(!backward.out_of_gamut, "gray {level} -> sRGB flagged");
        assert!(
            backward.result.is_gray(),
            "gray {level} -> sRGB lost neutrality: {:?}",
            backward.result
        );
        assert_eq!(
            (backward.result.r, backward.result.g, backward.result.b),
            (level, level, level),
            "gray {level} -> sRGB code values changed"
        );
    }

    // The neutral axis maps to itself under the combined matrices (row sums are exactly 1),
    // which is why gray survives the f32 lookup-table pipeline exactly.
    let mid_gray_record = srgb_to_p3.convert(Rgba8::rgb(128, 128, 128));
    assert_eq!(mid_gray_record.result, Rgba8::rgb(128, 128, 128));
}

// ---------------------------------------------------------------------------
// Boundary 4: alpha and premultiplication
// ---------------------------------------------------------------------------

#[test]
fn boundary_alpha_premultiplication() {
    // Alpha is untouched by RGB space conversion, including semi-transparent colors.
    let half_red = Rgba8::new(255, 0, 0, 128);
    let record = srgb_to_p3_settings().convert(half_red);
    assert_eq!(record.color.a, 128);
    assert_eq!(record.result.a, 128);

    // Premultiplication uses the renderer's rounding rule: (255, 128) -> 128.
    let premultiplied = half_red.premultiplied();
    assert_eq!(premultiplied.r, 128);
    assert_eq!(premultiplied.g, 0);
    assert_eq!(premultiplied.b, 0);
    assert_eq!(premultiplied.a, 128);

    // Unpremultiplying recovers the straight color for this exact pair.
    assert_eq!(premultiplied.to_straight(), half_red);

    // tiny-skia stores pixmap pixels premultiplied; a half-opacity red rect must land as
    // premultiplied red with alpha around 128, and the managed default path must produce
    // exactly the same bytes as the historical render entry point.
    let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="20" height="20" viewBox="0 0 20 20">
        <rect x="0" y="0" width="20" height="20" fill="#ff0000" fill-opacity="0.5"/>
    </svg>"##;
    let tree = usvg::Tree::from_str(svg, &usvg::Options::default()).unwrap();

    let mut plain = tiny_skia::Pixmap::new(20, 20).unwrap();
    render(&tree, tiny_skia::Transform::identity(), &mut plain.as_mut());

    let mut managed = tiny_skia::Pixmap::new(20, 20).unwrap();
    let report = render_with_color_management(
        &tree,
        tiny_skia::Transform::identity(),
        &mut managed.as_mut(),
        ColorSettings::default(),
    );

    // Default settings are undeclared sRGB -> sRGB identity: pixels must be identical.
    assert_eq!(plain.data(), managed.data());
    assert_eq!(report.records.len(), 1);
    assert!(!report.records[0].out_of_gamut);
    assert_eq!(report.records[0].result.a, 128);

    // Pixel (10, 10) is fully covered by the rect. Its byte layout is RGBA premultiplied.
    let offset = (10 * 20 + 10) * 4;
    let pixel = &managed.data()[offset..offset + 4];
    let (r, g, b, a) = (pixel[0], pixel[1], pixel[2], pixel[3]);
    assert_eq!((g, b), (0, 0));
    assert!((126..=130).contains(&a), "alpha={a}");
    assert!(
        r >= a.saturating_sub(2) && r <= a + 2,
        "premultiplied r={r} a={a}"
    );
}

// ---------------------------------------------------------------------------
// End-to-end record collection through the renderer
// ---------------------------------------------------------------------------

#[test]
fn render_collects_one_record_per_filled_path() {
    let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="200" viewBox="0 0 200 200">
        <rect id="r" x="0" y="0" width="50" height="50" fill="#ff0000"/>
        <rect id="g" x="50" y="0" width="50" height="50" fill="#00ff00"/>
        <rect id="b" x="100" y="0" width="50" height="50" fill="#ff00ff"/>
    </svg>"##;
    let tree = usvg::Tree::from_str(svg, &usvg::Options::default()).unwrap();
    let mut pixmap = tiny_skia::Pixmap::new(200, 200).unwrap();

    let report = render_with_color_management(
        &tree,
        tiny_skia::Transform::identity(),
        &mut pixmap.as_mut(),
        p3_to_srgb_settings(),
    );

    assert_eq!(report.records.len(), 3, "one record per filled rect");
    assert_eq!(report.out_of_gamut, 3, "all three P3 primaries exceed sRGB");
    for record in &report.records {
        assert_eq!(record.source_space, ColorSpace::DisplayP3);
        assert_eq!(record.target_space, ColorSpace::Srgb);
        assert!(record.declared);
    }

    // The rendered pixmap is non-empty and the clipped corners land on sRGB primaries.
    let red_pixel = &pixmap.data()[(25 * 200 + 25) * 4..][..4];
    assert_eq!(red_pixel[0], 255);
    assert_eq!(red_pixel[1], 0);
    assert_eq!(red_pixel[2], 0);
    assert_eq!(red_pixel[3], 255);
}

// ---------------------------------------------------------------------------
// Performance budget: 100k primitive conversions <= 50 ms
// ---------------------------------------------------------------------------

#[test]
fn convert_100k_primitives_under_50_ms() {
    let settings = p3_to_srgb_settings();

    // One warm-up conversion initializes the one-time transfer lookup tables; that cost is
    // setup, not part of the per-primitive conversion budget.
    std::hint::black_box(settings.convert(Rgba8::rgb(1, 2, 3)));

    let count = 100_000usize;
    let colors: Vec<Rgba8> = (0..count)
        .map(|index| {
            Rgba8::new(
                ((index * 37) % 256) as u8,
                ((index * 67 + 13) % 256) as u8,
                ((index * 131 + 7) % 256) as u8,
                255,
            )
        })
        .collect();

    let start = Instant::now();
    let records = settings.convert_batch(&colors);
    let elapsed = start.elapsed();

    let out_of_gamut = records.iter().filter(|record| record.out_of_gamut).count();
    let millis = elapsed.as_secs_f64() * 1000.0;
    println!(
        "PERF: {count} primitive conversions in {millis:.3} ms \
         ({:.1} M colors/s), out_of_gamut={out_of_gamut}, budget=50 ms",
        count as f64 / elapsed.as_secs_f64() / 1e6
    );

    assert_eq!(records.len(), count);
    assert!(
        elapsed < Duration::from_millis(50),
        "100k conversions took {millis:.2} ms, exceeding the 50 ms budget"
    );
    std::hint::black_box(records);
}

// ---------------------------------------------------------------------------
// CLI end-to-end: declaration + target + JSON record report
// ---------------------------------------------------------------------------

static CLI_COUNTER: AtomicU64 = AtomicU64::new(0);

#[test]
fn cli_writes_color_report_for_p3_document() {
    let Some(bin) = option_env!("CARGO_BIN_EXE_resvg") else {
        eprintln!("CARGO_BIN_EXE_resvg not set; skipping CLI smoke test");
        return;
    };

    let unique = CLI_COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "resvg-color-space-test-{}-{unique}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let svg_path: PathBuf = dir.join("p3.svg");
    let png_path: PathBuf = dir.join("out.png");
    let report_path: PathBuf = dir.join("report.json");

    std::fs::write(
        &svg_path,
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64" viewBox="0 0 64 64"
             color-space="display-p3">
            <rect width="64" height="64" fill="#ff0000"/>
        </svg>"##,
    )
    .unwrap();

    let output = std::process::Command::new(bin)
        .args([
            "--output-color-space",
            "srgb",
            "--gamut-policy",
            "clip",
            "--color-report",
            report_path.to_str().unwrap(),
            svg_path.to_str().unwrap(),
            png_path.to_str().unwrap(),
        ])
        .output()
        .expect("failed to run resvg CLI");

    assert!(
        output.status.success(),
        "CLI failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let png = std::fs::read(&png_path).unwrap();
    assert!(png.len() > 8 && &png[..8] == b"\x89PNG\r\n\x1a\n");

    let report = std::fs::read_to_string(&report_path).unwrap();
    assert!(
        report.contains("\"source_space\": \"display-p3\""),
        "{report}"
    );
    assert!(report.contains("\"target_space\": \"srgb\""), "{report}");
    assert!(report.contains("\"out_of_gamut\": 1"), "{report}");
    assert!(report.contains("\"color\":[255,0,0,255]"), "{report}");
    assert!(report.contains("\"result\":[255,0,0,255]"), "{report}");

    let _ = std::fs::remove_dir_all(&dir);
}
