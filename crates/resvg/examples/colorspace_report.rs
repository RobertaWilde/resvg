// Copyright 2026 the Resvg Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Prints the five-field conversion records for the four required boundaries and benchmarks
//! 100k primitive conversions against the 50 ms budget.
//!
//! Run with:
//! `cargo run --release -p resvg --example colorspace_report`

use std::time::Instant;

use resvg::ColorSettings;
use resvg::colorspace::{ColorSpace, DocumentColorSpace, GamutPolicy, Rgba8, report_to_json};

fn print_record(title: &str, settings: ColorSettings, color: Rgba8) {
    let record = settings.convert(color);
    println!("== {title}");
    println!(
        "   color={:?}  source={} (declared={})  target={}  result={:?}  out_of_gamut={}  policy={}",
        record.color,
        record.source_space,
        record.declared,
        record.target_space,
        record.result,
        record.out_of_gamut,
        record.gamut_policy,
    );
}

fn main() {
    println!("resvg color-space conversion report");
    println!("==================================");

    print_record(
        "undeclared document -> sRGB target (default fallback)",
        ColorSettings::default(),
        Rgba8::rgb(255, 0, 0),
    );

    print_record(
        "declared Display P3 red -> sRGB target (out-of-gamut, clip)",
        ColorSettings::new(ColorSpace::Srgb)
            .with_source(DocumentColorSpace::Declared(ColorSpace::DisplayP3)),
        Rgba8::rgb(255, 0, 0),
    );

    print_record(
        "sRGB gray 128 -> Display P3 target (neutral axis)",
        ColorSettings::new(ColorSpace::DisplayP3),
        Rgba8::rgb(128, 128, 128),
    );

    let alpha_color = Rgba8::new(255, 0, 0, 128);
    print_record(
        "sRGB half-transparent red -> Display P3 (alpha untouched)",
        ColorSettings::new(ColorSpace::DisplayP3),
        alpha_color,
    );
    println!(
        "   premultiplied for tiny-skia pixmap: {:?}",
        alpha_color.premultiplied()
    );

    print_record(
        "P3 out-of-gamut red with compress policy",
        ColorSettings::new(ColorSpace::Srgb)
            .with_source(DocumentColorSpace::Declared(ColorSpace::DisplayP3))
            .with_gamut_policy(GamutPolicy::Compress),
        Rgba8::rgb(255, 0, 0),
    );

    let settings = ColorSettings::new(ColorSpace::Srgb)
        .with_source(DocumentColorSpace::Declared(ColorSpace::DisplayP3));
    std::hint::black_box(settings.convert(Rgba8::rgb(1, 2, 3)));

    let count = 100_000usize;
    let colors: Vec<Rgba8> = (0..count)
        .map(|i| {
            Rgba8::new(
                ((i * 37) % 256) as u8,
                ((i * 67 + 13) % 256) as u8,
                ((i * 131 + 7) % 256) as u8,
                255,
            )
        })
        .collect();

    let start = Instant::now();
    let records = settings.convert_batch(&colors);
    let elapsed = start.elapsed();
    let millis = elapsed.as_secs_f64() * 1000.0;
    let out_of_gamut = records.iter().filter(|r| r.out_of_gamut).count();

    println!();
    println!("Performance (100k primitives, P3 -> sRGB, clip):");
    println!("  elapsed      : {millis:.3} ms");
    println!(
        "  throughput   : {:.1} colors/s",
        count as f64 / elapsed.as_secs_f64()
    );
    println!("  out-of-gamut : {out_of_gamut}");
    println!(
        "  budget 50 ms : {}",
        if millis < 50.0 { "PASS" } else { "FAIL" }
    );

    let sample = report_to_json(settings, &records[..4]);
    println!();
    println!("JSON report sample (first 4 records):");
    println!("{sample}");

    std::process::exit(if millis < 50.0 { 0 } else { 1 });
}
