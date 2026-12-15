use anyhow::{Result, bail, ensure};
use regex::Regex;

/// 用户输入解析结果
#[derive(Debug, Clone, PartialEq)]
pub enum Input {
    /// BV 号（已规范化）
    Bvid(String),
    /// 收藏夹 ID
    Fid(i64),
}

/// 解析单个输入：BV / av / 完整 URL / b23 短链（b23 需网络解析，返回 Url 变体交由上层处理）
#[derive(Debug, Clone, PartialEq)]
pub enum ParsedInput {
    Bvid(String),
    Av(i64),
    Url(String),
}

pub fn parse_input(raw: &str) -> Result<ParsedInput> {
    let raw = raw.trim();
    if raw.is_empty() {
        bail!("输入为空");
    }
    // BV 号
    if let Some(bvid) = normalize_bvid(raw) {
        return Ok(ParsedInput::Bvid(bvid));
    }
    // av 号
    if let Some(caps) = Regex::new(r"(?i)^av(\d+)$")?.captures(raw) {
        let aid = caps[1].parse::<i64>()?;
        return Ok(ParsedInput::Av(aid));
    }
    // URL（含 BV 或 av 的直接提取；b23 短链交给上层）
    if raw.starts_with("http://") || raw.starts_with("https://") {
        if let Some(bvid) = extract_bvid_from_url(raw) {
            return Ok(ParsedInput::Bvid(bvid));
        }
        if let Some(caps) = Regex::new(r"(?i)[?&/]av(\d+)")?.captures(raw) {
            let aid = caps[1].parse::<i64>()?;
            return Ok(ParsedInput::Av(aid));
        }
        return Ok(ParsedInput::Url(raw.to_string()));
    }
    bail!("无法识别的输入：{raw}（支持 BV 号 / av 号 / 视频 URL / b23 短链）")
}

/// 从文本中找出 BV 号（12 位，BV1 开头），返回规范化形式
pub fn normalize_bvid(raw: &str) -> Option<String> {
    let re = Regex::new(r"BV1[0-9A-Za-z]{9}").ok()?;
    re.find(raw).map(|m| m.as_str().to_string())
}

fn extract_bvid_from_url(url: &str) -> Option<String> {
    normalize_bvid(url)
}

/// BV → aid
pub fn bv_to_av(bvid: &str) -> Result<i64> {
    const ALPHABET: &[u8] = b"FcwAPNKTMug3GV5Lj7EJnHpWsx4tb8haYeviqBz6rkCy12mUSDQX9RdoZf";
    const XOR: i64 = 23442827791579;
    const MASK: i64 = 2251799813685247; // 2^51 - 1
    let bvid = bvid.trim();
    ensure!(
        bvid.len() == 12 && bvid.starts_with("BV1"),
        "BV 号格式非法：{bvid}"
    );
    let mut buf: Vec<u8> = bvid.as_bytes().to_vec();
    buf.swap(3, 9);
    buf.swap(4, 7);
    let mut packed: i64 = 0;
    for &b in &buf[3..12] {
        let digit = ALPHABET
            .iter()
            .position(|&c| c == b)
            .map(|p| p as i64)
            .ok_or_else(|| anyhow::anyhow!("BV 号含非法字符：{}", b as char))?;
        packed = packed * 58 + digit;
    }
    let aid = (packed & MASK) ^ XOR;
    ensure!(aid > 0, "BV 号解码结果非法：{bvid}");
    Ok(aid)
}

/// aid → BV（BvToAv 的逆运算，用于 av 输入）
pub fn av_to_bv(aid: i64) -> Result<String> {
    const ALPHABET: &[u8] = b"FcwAPNKTMug3GV5Lj7EJnHpWsx4tb8haYeviqBz6rkCy12mUSDQX9RdoZf";
    const XOR: i64 = 23442827791579;
    const MASK: i64 = 2251799813685247;
    ensure!(aid > 0, "av 号非法：{aid}");
    let packed = (aid ^ XOR) | (1i64 << 51);
    // 先在完整 12 字节串上生成 BV1 + 9 位 58 进制数字，再做与解码相同的下标交换
    let mut buf = [0u8; 12];
    buf[..3].copy_from_slice(b"BV1");
    let mut v = packed;
    for i in (3..12).rev() {
        buf[i] = ALPHABET[(v % 58) as usize];
        v /= 58;
    }
    buf.swap(3, 9);
    buf.swap(4, 7);
    Ok(std::str::from_utf8(&buf)?.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_bv_av_roundtrip() {
        for (bvid, aid) in [
            ("BV17x411w7KC", 170001i64),
            ("BV1134y1g7Vq", 832246077),
            ("BV19x411F7m7", 457094),
            ("BV1Ax411F7Pe", 287966),
            ("BV1L9Uoa9EUx", 111298867365120),
            ("BV1cTWU6KE9R", 117599123802618),
            ("BV1zYnQ6PEew", 117504919735279),
            ("BV1JM4y1q7ev", 911291923),
            ("BV1QJmaYKEv4", 113469915398413),
        ] {
            assert_eq!(bv_to_av(bvid).unwrap(), aid, "bv_to_av({bvid})");
            assert_eq!(av_to_bv(aid).unwrap(), bvid, "av_to_bv({aid})");
        }
        assert!(bv_to_av("BV12").is_err());
        assert!(bv_to_av("").is_err());
    }

    #[test]
    fn test_parse_input() {
        assert_eq!(
            parse_input("BV1JM4y1q7ev").unwrap(),
            ParsedInput::Bvid("BV1JM4y1q7ev".into())
        );
        assert_eq!(parse_input("av826929911").unwrap(), ParsedInput::Av(826929911));
        assert_eq!(
            parse_input("https://www.bilibili.com/video/BV1JM4y1q7ev/?p=2").unwrap(),
            ParsedInput::Bvid("BV1JM4y1q7ev".into())
        );
        assert!(matches!(
            parse_input("https://b23.tv/abc123").unwrap(),
            ParsedInput::Url(_)
        ));
    }
}
