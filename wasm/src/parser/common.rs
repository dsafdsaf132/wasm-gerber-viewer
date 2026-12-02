#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ZeroSuppression {
    Leading,
    Trailing,
}

#[derive(Clone, Copy, Debug)]
pub struct CoordinateFormat {
    pub integer_digits: u32,
    pub decimal_digits: u32,
    pub zero_suppression: ZeroSuppression,
}

pub fn read_number(text: &str, allow_decimal: bool) -> Option<&str> {
    let bytes = text.as_bytes();
    let mut end = 0;
    while end < bytes.len() {
        let b = bytes[end];
        if b.is_ascii_digit() || b == b'+' || b == b'-' || (allow_decimal && b == b'.') {
            end += 1;
        } else {
            break;
        }
    }

    (end > 0).then_some(&text[..end])
}

pub fn read_word_value(line: &str, word: char, allow_decimal: bool) -> Option<&str> {
    let index = line.find(word)?;
    read_number(&line[index + word.len_utf8()..], allow_decimal)
}

pub fn parse_g_code(line: &str) -> Option<u32> {
    let rest = line.strip_prefix('G')?;
    let bytes = rest.as_bytes();
    let mut end = 0;
    while end < bytes.len() && bytes[end].is_ascii_digit() {
        end += 1;
    }
    if end == 0 {
        return None;
    }

    rest[..end].parse::<u32>().ok()
}

pub fn line_has_g_code(line: &str, code: u32) -> bool {
    line.char_indices()
        .filter(|(_, ch)| *ch == 'G')
        .any(|(index, _)| parse_g_code(&line[index..]) == Some(code))
}

pub fn find_g_code_index(line: &str, code: u32) -> Option<usize> {
    line.char_indices()
        .filter(|(_, ch)| *ch == 'G')
        .find_map(|(index, _)| (parse_g_code(&line[index..]) == Some(code)).then_some(index))
}

pub fn parse_decimal_number(token: &str, context: &str) -> Result<f32, String> {
    token
        .parse::<f32>()
        .map_err(|_| format!("Invalid {context} number `{token}`"))
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CommandTokens<'a> {
    pub x: Option<&'a str>,
    pub y: Option<&'a str>,
    pub i: Option<&'a str>,
    pub j: Option<&'a str>,
    pub d: Option<&'a str>,
}

#[inline]
fn scan_coord<'a>(line: &'a str, bytes: &[u8], idx: &mut usize) -> Option<&'a str> {
    *idx += 1;
    let start = *idx;
    while *idx < bytes.len() {
        let b = bytes[*idx];
        if b.is_ascii_digit() || b == b'+' || b == b'-' || b == b'.' {
            *idx += 1;
        } else {
            break;
        }
    }
    (*idx > start).then(|| &line[start..*idx])
}

#[inline]
fn scan_digits<'a>(line: &'a str, bytes: &[u8], idx: &mut usize) -> Option<&'a str> {
    *idx += 1;
    let start = *idx;
    while *idx < bytes.len() && bytes[*idx].is_ascii_digit() {
        *idx += 1;
    }
    (*idx > start).then(|| &line[start..*idx])
}

/// Zero-allocation extractor for X, Y, I, J, D coordinate and action tokens.
/// Single linear pass over bytes, avoiding all heap allocations.
#[inline]
pub fn extract_command_tokens(line: &str) -> CommandTokens<'_> {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut tokens = CommandTokens::default();
    let mut idx = 0;

    while idx < len {
        match bytes[idx] {
            b'X' if tokens.x.is_none() => tokens.x = scan_coord(line, bytes, &mut idx),
            b'Y' if tokens.y.is_none() => tokens.y = scan_coord(line, bytes, &mut idx),
            b'I' if tokens.i.is_none() => tokens.i = scan_coord(line, bytes, &mut idx),
            b'J' if tokens.j.is_none() => tokens.j = scan_coord(line, bytes, &mut idx),
            b'D' if tokens.d.is_none() => tokens.d = scan_digits(line, bytes, &mut idx),
            _ => idx += 1,
        }
    }

    tokens
}

const POW10: [f32; 10] = [
    1.0,
    10.0,
    100.0,
    1000.0,
    10000.0,
    100000.0,
    1000000.0,
    10000000.0,
    100000000.0,
    1000000000.0,
];

pub fn parse_omitted_decimal_number(
    token: &str,
    format: CoordinateFormat,
    context: &str,
) -> Result<f32, String> {
    let (sign, digits) = if let Some(stripped) = token.strip_prefix('-') {
        (-1.0f32, stripped.as_bytes())
    } else if let Some(stripped) = token.strip_prefix('+') {
        (1.0f32, stripped.as_bytes())
    } else {
        (1.0f32, token.as_bytes())
    };

    if digits.is_empty() {
        return Err(format!("Invalid {context} number `{token}`"));
    }

    let parsed = super::simd_scan::parse_decimal_digits(digits)
        .and_then(|value| i64::try_from(value).ok())
        .ok_or_else(|| {
            format!("Invalid {context} number `{token}` (integer overflow or invalid digit)")
        })?;
    let mut value = parsed;

    if let ZeroSuppression::Trailing = format.zero_suppression {
        let total_digits = (format.integer_digits + format.decimal_digits) as usize;
        if digits.len() < total_digits {
            let missing = (total_digits - digits.len()) as u32;
            let multiplier = 10_i64.checked_pow(missing).ok_or_else(|| {
                format!("Invalid {context} format specifier (missing digits too large)")
            })?;
            value = value.checked_mul(multiplier).ok_or_else(|| {
                format!("Invalid {context} number `{token}` (trailing padding overflow)")
            })?;
        }
    }

    let divisor = if (format.decimal_digits as usize) < POW10.len() {
        POW10[format.decimal_digits as usize]
    } else {
        10.0f32.powi(format.decimal_digits as i32)
    };
    Ok(sign * value as f32 / divisor)
}

pub const NANOMETERS_PER_MM: i64 = 1_000_000;
pub const NANOMETERS_PER_INCH: i64 = 25_400_000;
#[allow(dead_code)]
pub const NANOMETERS_PER_MIL: i64 = 25_400;

const POW10_I64: [i64; 10] = [
    1,
    10,
    100,
    1_000,
    10_000,
    100_000,
    1_000_000,
    10_000_000,
    100_000_000,
    1_000_000_000,
];

pub fn parse_decimal_nanometers(
    token: &str,
    unit_multiplier_nm: i64,
    context: &str,
) -> Result<i64, String> {
    let (is_neg, rest) = if let Some(stripped) = token.strip_prefix('-') {
        (true, stripped)
    } else if let Some(stripped) = token.strip_prefix('+') {
        (false, stripped)
    } else {
        (false, token)
    };

    let (int_str, frac_str) = match rest.split_once('.') {
        Some((i, f)) => (i, f),
        None => (rest, ""),
    };

    if int_str.is_empty() && frac_str.is_empty() {
        return Err(format!("Invalid {context} number `{token}`"));
    }

    // Fast i64 path for typical CAD coordinates (avoids software i128 mul/div on wasm32).
    if int_str.len() <= 9 && frac_str.len() <= 9 && unit_multiplier_nm.unsigned_abs() <= 25_400_000
    {
        let int_part = if int_str.is_empty() {
            0_i64
        } else {
            super::simd_scan::parse_decimal_digits(int_str.as_bytes())
                .map(|v| v as i64)
                .ok_or_else(|| format!("Invalid {context} integer part `{token}`"))?
        };
        let base_nm = int_part * unit_multiplier_nm;
        let frac_nm = if frac_str.is_empty() {
            0_i64
        } else {
            let frac_part = super::simd_scan::parse_decimal_digits(frac_str.as_bytes())
                .map(|v| v as i64)
                .ok_or_else(|| format!("Invalid {context} fraction `{token}`"))?;
            let divisor = POW10_I64[frac_str.len()];
            (frac_part * unit_multiplier_nm + divisor / 2) / divisor
        };
        let total = base_nm + frac_nm;
        return Ok(if is_neg { -total } else { total });
    }

    let sign = if is_neg { -1_i128 } else { 1_i128 };
    let int_part = if int_str.is_empty() {
        0_i128
    } else {
        if !int_str.bytes().all(|b| b.is_ascii_digit()) {
            return Err(format!("Invalid {context} integer part `{token}`"));
        }
        int_str
            .parse::<i128>()
            .map_err(|_| format!("Invalid {context} integer part `{token}`"))?
    };

    let mult = unit_multiplier_nm as i128;
    let base_nm = int_part
        .checked_mul(mult)
        .ok_or_else(|| format!("Invalid {context} number `{token}` (nanometer overflow)"))?;

    if frac_str.is_empty() {
        return i64::try_from(sign * base_nm)
            .map_err(|_| format!("Invalid {context} number `{token}` (nanometer overflow)"));
    }

    if !frac_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("Invalid {context} fraction `{token}`"));
    }

    let eff_len = frac_str.len().min(18);
    let eff_frac = &frac_str[..eff_len];
    let frac_part = eff_frac
        .parse::<i128>()
        .map_err(|_| format!("Invalid {context} fraction `{token}`"))?;

    let divisor = 10_i128.pow(eff_len as u32);
    let frac_nm = (frac_part * mult + divisor / 2) / divisor;
    let total_nm = base_nm
        .checked_add(frac_nm)
        .and_then(|v| sign.checked_mul(v))
        .ok_or_else(|| format!("Invalid {context} number `{token}` (nanometer overflow)"))?;

    i64::try_from(total_nm)
        .map_err(|_| format!("Invalid {context} number `{token}` (nanometer overflow)"))
}

pub fn parse_omitted_decimal_nanometers(
    token: &str,
    format: CoordinateFormat,
    unit_multiplier_nm: i64,
    context: &str,
) -> Result<i64, String> {
    let (sign, digits) = if let Some(stripped) = token.strip_prefix('-') {
        (-1_i64, stripped.as_bytes())
    } else if let Some(stripped) = token.strip_prefix('+') {
        (1_i64, stripped.as_bytes())
    } else {
        (1_i64, token.as_bytes())
    };

    if digits.is_empty() {
        return Err(format!("Invalid {context} number `{token}`"));
    }

    let parsed = super::simd_scan::parse_decimal_digits(digits)
        .and_then(|value| i64::try_from(value).ok())
        .ok_or_else(|| {
            format!("Invalid {context} number `{token}` (integer overflow or invalid digit)")
        })?;
    let mut value = parsed;

    if let ZeroSuppression::Trailing = format.zero_suppression {
        let total_digits = (format.integer_digits + format.decimal_digits) as usize;
        if digits.len() < total_digits {
            let missing = (total_digits - digits.len()) as u32;
            let multiplier = 10_i64.checked_pow(missing).ok_or_else(|| {
                format!("Invalid {context} format specifier (missing digits too large)")
            })?;
            value = value.checked_mul(multiplier).ok_or_else(|| {
                format!("Invalid {context} number `{token}` (trailing padding overflow)")
            })?;
        }
    }

    let dec_digits = format.decimal_digits;
    let divisor = 10_i64.checked_pow(dec_digits).unwrap_or(i64::MAX);

    let mul = value.saturating_mul(unit_multiplier_nm);
    let result = (mul.saturating_add(divisor / 2)) / divisor;

    Ok(sign * result)
}

pub fn parse_coordinate_number_nm(
    token: &str,
    format: CoordinateFormat,
    unit_multiplier_nm: i64,
    context: &str,
) -> Result<i64, String> {
    if token.as_bytes().contains(&b'.') {
        parse_decimal_nanometers(token, unit_multiplier_nm, context)
    } else {
        parse_omitted_decimal_nanometers(token, format, unit_multiplier_nm, context)
    }
}

pub fn parse_dimension_nm(param: &str, unit_multiplier: f32) -> Result<i64, String> {
    let trimmed = param.trim();
    if (unit_multiplier - 25.4).abs() < 1e-4 {
        parse_decimal_nanometers(trimmed, NANOMETERS_PER_INCH, "dimension")
    } else if (unit_multiplier - 1.0).abs() < 1e-4 {
        parse_decimal_nanometers(trimmed, NANOMETERS_PER_MM, "dimension")
    } else {
        let val = trimmed
            .parse::<f64>()
            .map_err(|_| format!("Invalid dimension `{trimmed}`"))?;
        Ok((val * unit_multiplier as f64 * 1_000_000.0).round() as i64)
    }
}

pub fn parse_dimension_mm(param: &str, unit_multiplier: f32) -> Result<f32, String> {
    let trimmed = param.trim();
    if (unit_multiplier - 25.4).abs() < 1e-4 {
        let nm = parse_decimal_nanometers(trimmed, NANOMETERS_PER_INCH, "dimension")?;
        Ok((nm as f64 / 1_000_000.0) as f32)
    } else if (unit_multiplier - 1.0).abs() < 1e-4 {
        let nm = parse_decimal_nanometers(trimmed, NANOMETERS_PER_MM, "dimension")?;
        Ok((nm as f64 / 1_000_000.0) as f32)
    } else {
        let val = trimmed
            .parse::<f32>()
            .map_err(|_| format!("Invalid dimension `{trimmed}`"))?;
        Ok(val * unit_multiplier)
    }
}

pub fn parse_coordinate_number(
    token: &str,
    format: CoordinateFormat,
    unit_multiplier: f32,
    context: &str,
) -> Result<f32, String> {
    let value = if token.as_bytes().contains(&b'.') {
        parse_decimal_number(token, context)?
    } else {
        parse_omitted_decimal_number(token, format, context)?
    };

    Ok(value * unit_multiplier)
}

#[cfg(test)]
mod tests;
