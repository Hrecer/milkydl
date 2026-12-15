use std::time::Duration;

use anyhow::{Context, Result, bail};
use qrcode::QrCode;
use serde_json::json;

use crate::bilibili::{Client, Credential, PollStatus};
use crate::state::State;

/// 扫码登录（generate/poll 流程）。
/// 登录成功后凭据写入 state_root/state.bin（DPAPI 加密）；buvid3 一并获取。
/// `json=true` 时输出 NDJSON 事件（App 用）：hello/qrcode/pending/success/error。
pub async fn login(state_root: &std::path::Path, json: bool) -> Result<()> {
    let emit = |value: serde_json::Value| {
        if json {
            println!("{value}");
        }
    };

    let client = Client::new();
    let qrcode = Credential::generate_qrcode(&client)
        .await
        .context("获取登录二维码失败")?;
    if json {
        emit(json!({
            "type": "qrcode",
            "url": qrcode.url,
            "svg": qr_svg(&qrcode.url)?,
        }));
    } else {
        print_qr(&qrcode.url)?;
        println!("请使用 B 站手机客户端扫码登录（180 秒内有效）");
    }

    for i in 1..=90 {
        let status = Credential::poll_qrcode(&client, &qrcode.qrcode_key)
            .await
            .context("轮询登录状态失败")?;
        match status {
            PollStatus::Success { credential } => {
                let mut state = State::load(state_root)?;
                state.credential = credential;
                state.clear_suspend();
                state.save(state_root)?;
                if json {
                    emit(json!({ "type": "success", "statePath": State::path(state_root).to_string_lossy() }));
                } else {
                    println!("\n登录成功，凭据已保存到 {}", State::path(state_root).display());
                }
                return Ok(());
            }
            PollStatus::Pending { message, scanned } => {
                if json {
                    // 只发状态变化，避免每 2 秒刷一条
                    if i == 1 || scanned {
                        emit(json!({ "type": "pending", "message": message, "scanned": scanned }));
                    }
                } else if i == 1 || scanned {
                    // 只打印状态变化，避免刷屏
                    println!("[{i}/90] {message}");
                }
            }
            PollStatus::Expired { message } => {
                if json {
                    emit(json!({ "type": "error", "message": message, "fatal": true }));
                }
                bail!("二维码已过期：{message}（重新运行 milkydl login）");
            }
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    if json {
        emit(json!({ "type": "error", "message": "轮询超时，登录未完成", "fatal": true }));
    }
    bail!("轮询超时，登录未完成");
}

/// 二维码 → SVG 字符串（App 直接内联显示，不依赖图片编码）
///
/// qrcode crate 按「模块像素」输出固定的 width/height（如 245px），内联到固定尺寸容器里会被裁切。
/// 这里去掉 XML 声明（内联进 HTML 时多余），保留 viewBox；App 端用 CSS 让 SVG 填满容器，
/// 由 viewBox 保证等比缩放、不裁切。
fn qr_svg(url: &str) -> Result<String> {
    let code = QrCode::new(url.as_bytes()).context("二维码编码失败")?;
    let svg = code
        .render::<qrcode::render::svg::Color>()
        .min_dimensions(240, 240)
        .dark_color(qrcode::render::svg::Color("#191a1c"))
        .light_color(qrcode::render::svg::Color("#f5f6f2"))
        .build();
    Ok(svg
        .strip_prefix("<?xml version=\"1.0\" standalone=\"yes\"?>")
        .unwrap_or(&svg)
        .to_string())
}

/// 用字符画在终端打印二维码
fn print_qr(url: &str) -> Result<()> {
    let code = QrCode::new(url.as_bytes()).context("二维码编码失败")?;
    let matrix = code.to_colors();
    let width = code.width();
    // 每个模块用两个字符宽、上下半块合并输出，保证比例
    for y in (0..width).step_by(2) {
        let mut line = String::new();
        for x in 0..width {
            let top = matrix[y * width + x] == qrcode::Color::Dark;
            let bottom = y + 1 < width && matrix[(y + 1) * width + x] == qrcode::Color::Dark;
            line.push(match (top, bottom) {
                (true, true) => '█',
                (true, false) => '▀',
                (false, true) => '▄',
                (false, false) => ' ',
            });
        }
        println!("{line}");
    }
    Ok(())
}
