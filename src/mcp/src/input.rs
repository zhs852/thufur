use serde_json::Value;

pub fn window_control(arguments: &Value) -> Result<String, String> {
    let window = arguments["window"].as_u64().ok_or("window is required")?;
    let action = arguments["action"].as_str().ok_or("action is required")?;
    let number = |key: &str| {
        arguments[key]
            .as_i64()
            .ok_or_else(|| format!("{key} is required for frame"))
    };
    match action {
        "activate" | "minimize" | "close" => Ok(format!("{window} {action}")),
        "frame" => Ok(format!(
            "{window} frame {} {} {} {}",
            number("x")?,
            number("y")?,
            number("width")?,
            number("height")?
        )),
        other => Err(format!("not an action: {other}")),
    }
}

pub fn usages(keys: &str) -> Result<Vec<u8>, String> {
    keys.split('+')
        .map(|key| {
            let name = key.trim().to_ascii_lowercase().replace(['_', ' '], "");
            let usage = match name.as_bytes() {
                [letter @ b'a'..=b'z'] => Some(0x04 + letter - b'a'),
                [b'0'] => Some(0x27),
                [digit @ b'1'..=b'9'] => Some(0x1e + digit - b'1'),
                [b'f', ..] if name[1..].parse::<u8>().is_ok_and(|n| (1..=12).contains(&n)) => {
                    Some(0x39 + name[1..].parse::<u8>().unwrap_or(0))
                }
                _ => match name.as_str() {
                    "enter" | "return" => Some(0x28),
                    "escape" | "esc" => Some(0x29),
                    "backspace" => Some(0x2a),
                    "tab" => Some(0x2b),
                    "space" => Some(0x2c),
                    "capslock" => Some(0x39),
                    "printscreen" => Some(0x46),
                    "insert" => Some(0x49),
                    "home" => Some(0x4a),
                    "pageup" => Some(0x4b),
                    "delete" | "del" => Some(0x4c),
                    "end" => Some(0x4d),
                    "pagedown" => Some(0x4e),
                    "right" => Some(0x4f),
                    "left" => Some(0x50),
                    "down" => Some(0x51),
                    "up" => Some(0x52),
                    "menu" | "apps" => Some(0x65),
                    "ctrl" | "control" => Some(0xe0),
                    "shift" => Some(0xe1),
                    "alt" => Some(0xe2),
                    "win" | "windows" | "super" | "meta" => Some(0xe3),
                    _ => None,
                },
            };
            usage
                .map(Ok)
                .unwrap_or_else(|| match name.strip_prefix("0x") {
                    Some(hex) => u8::from_str_radix(hex, 16),
                    None => name.parse(),
                })
                .map_err(|_| format!("not a key: {}", key.trim()))
        })
        .collect()
}

fn position(
    arguments: &Value,
    x: &str,
    y: &str,
    (width, height): (u32, u32),
) -> Result<(u16, u16), String> {
    let coordinate = |key: &str, limit: u32| {
        let value = arguments[key]
            .as_f64()
            .ok_or_else(|| format!("{key} is required"))?;
        Ok::<_, String>(((value / f64::from(limit.max(1))).clamp(0.0, 1.0) * 32767.0) as u16)
    };
    Ok((coordinate(x, width)?, coordinate(y, height)?))
}

/// Button bits are left, right, middle from bit 0.
pub fn gesture(
    name: &str,
    arguments: &Value,
    size: (u32, u32),
) -> Result<Vec<(u16, u16, u8)>, String> {
    /// The moves between a drag's ends, so the guest sees it move.
    const STEPS: u16 = 10;
    let button = match arguments["button"].as_str().unwrap_or("left") {
        "left" => 1,
        "right" => 2,
        "middle" => 4,
        other => return Err(format!("not a button: {other}")),
    };
    let (x, y) = position(arguments, "x", "y", size)?;
    if name == "click" {
        return Ok(vec![(x, y, 0), (x, y, button), (x, y, 0)]);
    }
    let (to_x, to_y) = position(arguments, "to_x", "to_y", size)?;
    let between = |from: u16, to: u16, step: u16| {
        (i32::from(from) + (i32::from(to) - i32::from(from)) * i32::from(step) / i32::from(STEPS))
            as u16
    };
    let mut states = vec![(x, y, 0), (x, y, button)];
    states.extend((1..=STEPS).map(|step| (between(x, to_x, step), between(y, to_y, step), button)));
    states.push((to_x, to_y, 0));
    Ok(states)
}

/// Returns `(x, y, vertical, horizontal)` with positive detents up and right.
pub fn scroll(arguments: &Value, size: (u32, u32)) -> Result<(u16, u16, i8, i8), String> {
    let (x, y) = position(arguments, "x", "y", size)?;
    let amount = arguments["amount"].as_i64().unwrap_or(3);
    if !(1..=20).contains(&amount) {
        return Err("amount must be 1 to 20".into());
    }
    let amount = amount as i8;
    let (vertical, horizontal) = match arguments["direction"].as_str() {
        Some("up") => (amount, 0),
        Some("down") => (-amount, 0),
        Some("left") => (0, -amount),
        Some("right") => (0, amount),
        Some(other) => return Err(format!("not a direction: {other}")),
        None => return Err("direction is required".into()),
    };
    Ok((x, y, vertical, horizontal))
}
