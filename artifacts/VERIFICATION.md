# resvg 色彩空间转换特性 — 交付与验证记录（UID 72116）

## 需求对照

| 题目要求 | 实现位置 | 验证证据 |
| --- | --- | --- |
| 色彩空间显式转换（sRGB ↔ Display P3，含 Linear-sRGB） | `crates/resvg/src/colorspace.rs`：`ColorSpace`、sRGB/Display-P3 D65 矩阵（与 Servo/Firefox 及公开矩阵一致）、传递函数 LUT | 单元测试 `srgb_red_to_p3_is_in_gamut_and_changes_codes`、`p3_primary_to_srgb_is_out_of_gamut_and_clips`；集成测试 `boundary_out_of_gamut_color_is_flagged_and_mapped` |
| 按文档声明确定源空间 | `DocumentColorSpace::{Undeclared, Declared}`、`declaration_from_svg()` 读取根 `<svg>` 的 `color-space` / `data-color-space`；CLI `--source-color-space` 可覆盖 | `boundary_undeclared_color_space_defaults_to_srgb`、`declaration_parsing`、CLI 测试 `cli_writes_color_report_for_p3_document` |
| 按输出目标转换 | `ColorSettings.target` + `resvg::render_with_color_management()` / `render_node_with_color_management()`；CLI `--output-color-space`；纯色与渐变停止色均经过管线（`crates/resvg/src/path.rs`、`crates/resvg/src/render.rs` 的 `Context.color: Option<Rc<ColorManager>>` 贯穿 group/layer/pattern/mask） | `render_collects_one_record_per_filled_path`；`artifacts/color-demo/srgb-to-p3.json` 与导出 PNG 像素逐值一致（见下） |
| 越界色域处理 | 转换后线性空间逐通道判定（`GAMUT_EPSILON`），记录 `out_of_gamut`；策略 `GamutPolicy::Clip`（默认硬裁剪）与 `Compress`（按亮度中性轴压缩色度） | 集成 `boundary_out_of_gamut_color_is_flagged_and_mapped`；单元 `compress_policy_keeps_out_of_gamut_flag_but_softens_result` |
| 「颜色-源空间-目标空间-转换结果-是否越界」记录 | `ColorConversionRecord { color, source_space, target_space, result, out_of_gamut, declared, gamut_policy }`；`ColorManager` 收集 `Vec<ColorConversionRecord>`，`ColorRenderReport.records` 返回；`report_to_json()` / CLI `--color-report` 输出 JSON | 全部测试断言该结构；`artifacts/color-demo/*.json` 为真实运行产物 |
| 性能：10 万图元转换 ≤ 50 ms | `ColorSettings::convert_batch()`：256 项解码 LUT + 65536 项编码 LUT、共享表引用、`#[inline(always)]` 热核、无逐色堆分配 | debug 测试实测 6.2–6.7 ms；release example 实测 1.1–1.4 ms（约 73–91 M colors/s），断言 `< 50 ms` 通过 |
| 边界：未声明色彩空间 | 未声明 → 解析为 `Srgb` 且 `declared=false`，同空间短路恒等 | `boundary_undeclared_color_space_defaults_to_srgb` |
| 边界：越界色 | P3 三原色 → sRGB 均标记越界并裁剪；sRGB→P3 不越界但码值改变；Compress 产出不同结果 | `boundary_out_of_gamut_color_is_flagged_and_mapped` |
| 边界：灰度 | 0/1/17/64/127/128/200/254/255 双向转换保持 R=G=B 且码值不变（D65 同白点矩阵行和为 1） | `boundary_grayscale_is_preserved_in_both_directions`、单元 `gray_is_neutral_across_spaces` |
| 边界：透明度预乘 | 转换只作用于 straight RGBA，alpha 原样保留；提供 `Rgba8::premultiplied()` / `PremultipliedRgba8::to_straight()`（与 tiny-skia 相同取整）；端到端校验 tiny-skia 预乘像素与默认路径字节一致 | `boundary_alpha_premultiplication`、单元 `premultiplied_matches_tiny_skia_roundtrip` |

## 测试结果（本机 Rust 1.99.1，16 核）

- `cargo test -p resvg --test color_space`：7 passed / 0 failed（含 4 条边界、100k 性能、端到端记录、CLI 冒烟）。
- `cargo test -p resvg --lib`：11 passed / 0 failed（含 9 个 colorspace 单元测试，覆盖 sRGB/P3/Linear-sRGB）。
- `cargo test -p resvg --test integration`：1829 passed / 0 failed（仓库自带 1820 个 SVG + 参考 PNG 像素回归，默认渲染路径行为不变）。
- release：`cargo test -p resvg --release --test color_space` 7 passed，PERF 1.099 ms。
- `cargo fmt --all --check` 通过；`.github/copyright.sh` 通过；`cargo check -p resvg --no-default-features`、`cargo check -p resvg-capi`（默认与 `--no-default-features`）均通过。
- 新增代码 clippy 无警告（仓库既有 usvg/resvg 警告为基线自带）。

## 复现命令

```bash
# 测试（含 50ms 性能断言，输出 PERF 行）
cargo test -p resvg --test color_space -- --nocapture

# 性能 + 四条边界演示（release）
cargo run --release -p resvg --example colorspace_report

# CLI：P3 声明文档导出 sRGB 目标并写记录
resvg --output-color-space srgb \
  --color-report p3-to-srgb.json \
  p3-palette.svg p3-palette-srgb.png

# CLI：未声明 sRGB 文档导出 Display P3 目标
resvg --output-color-space display-p3 \
  --color-report srgb-to-p3.json \
  srgb-palette.svg srgb-palette-p3.png
```

## 端到端像素核对

用标准库 PNG 解码器抽取 `artifacts/color-demo/srgb-palette-*.png` 六个色块中心像素，
与 `srgb-to-p3.json` / `srgb-to-srgb.json` 中记录的 `result` 完全一致
（半透明块存在 ±1 的光栅化/反预乘取整差异，属渲染器正常舍入）。

## 演示产物

- `artifacts/color-demo/p3-palette.svg`：根节点声明 `color-space="display-p3"`，含 P3 三原色、灰阶、半透明红。
- `artifacts/color-demo/srgb-palette.svg`：未声明的 sRGB 调色板（含半透明色）。
- `artifacts/color-demo/*.json`：CLI 生成的逐图元记录报告。
- `artifacts/color-demo/*.png`：sRGB / P3 目标导出图（目视外观一致，码值按空间转换）。
- `artifacts/colorspace-demo.txt`：release example 完整输出。
- `artifacts/color-demo/final-test-output.txt`：最终测试与性能输出。
