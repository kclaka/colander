use std::time::Duration;

pub(super) struct CacheControl {
    pub(super) max_age: Option<Duration>,
}

impl CacheControl {
    /// Parse response directives across all field lines. A malformed field or a
    /// directive that forbids shared storage makes the response ineligible.
    pub(super) fn parse<'a>(fields: impl IntoIterator<Item = &'a str>) -> Option<Self> {
        let mut max_age = None;
        let mut shared_max_age = None;
        for mut field in fields {
            loop {
                field = field.trim_start_matches([',', ' ', '\t']);
                if field.is_empty() {
                    break;
                }
                let name = take_token(&mut field)?;
                field = field.trim_start();
                let argument = if let Some(rest) = field.strip_prefix('=') {
                    field = rest.trim_start();
                    Some(take_argument(&mut field)?)
                } else {
                    None
                };
                field = field.trim_start();
                if !field.is_empty() && !field.starts_with(',') {
                    return None;
                }
                if ["no-store", "no-cache", "private"]
                    .iter()
                    .any(|s| name.eq_ignore_ascii_case(s))
                {
                    return None;
                }
                let target = if name.eq_ignore_ascii_case("s-maxage") {
                    &mut shared_max_age
                } else if name.eq_ignore_ascii_case("max-age") {
                    &mut max_age
                } else {
                    continue;
                };
                if target.is_some() {
                    return None;
                }
                *target = Some(delta_seconds(argument?)?);
            }
        }
        Some(Self {
            max_age: shared_max_age.or(max_age),
        })
    }
}

fn take_token<'a>(field: &mut &'a str) -> Option<&'a str> {
    // RFC 9110 section 5.6.2 defines the token alphabet for names and arguments.
    let len = field
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(b))
        .count();
    if len == 0 {
        return None;
    }
    let (token, rest) = field.split_at(len);
    *field = rest;
    Some(token)
}

fn take_argument<'a>(field: &mut &'a str) -> Option<&'a str> {
    let Some(quoted) = field.strip_prefix('"') else {
        return take_token(field);
    };
    let mut bytes = quoted.bytes().enumerate();
    while let Some((index, byte)) = bytes.next() {
        match byte {
            b'\\' => {
                bytes.next()?;
            }
            b'"' => {
                *field = &quoted[index + 1..];
                return Some(&quoted[..index]);
            }
            _ => {}
        }
    }
    None
}

fn delta_seconds(argument: &str) -> Option<Duration> {
    if argument.is_empty() {
        return None;
    }
    let mut bytes = argument.bytes();
    let mut seconds = 0u64;
    while let Some(byte) = bytes.next() {
        let digit = if byte == b'\\' { bytes.next()? } else { byte };
        if !digit.is_ascii_digit() {
            return None;
        }
        seconds = seconds
            .checked_mul(10)?
            .checked_add(u64::from(digit - b'0'))?;
    }
    Some(Duration::from_secs(seconds))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_freshness_takes_precedence_across_field_lines() {
        for fields in [
            ["s-maxage=5, max-age=60", ""],
            ["max-age=60", r#", S-Maxage = "5", "#],
        ] {
            assert_eq!(
                CacheControl::parse(fields).unwrap().max_age,
                Some(Duration::from_secs(5))
            );
        }
        assert!(CacheControl::parse(["max-age=1", "max-age=2"]).is_none());
    }

    #[test]
    fn quoted_pairs_and_commas_stay_with_the_argument() {
        let field = r#"note="first\", private, last\\", s-maxage="\1\2""#;
        assert_eq!(
            CacheControl::parse([field]).unwrap().max_age,
            Some(Duration::from_secs(12))
        );
        assert!(CacheControl::parse([r#"note="one, no-cache, two", private"#]).is_none());
    }

    #[test]
    fn prohibited_and_malformed_directives_bypass_storage() {
        for field in [
            r#"private="x,y""#,
            r#"no-cache="foo""#,
            "no-store",
            "max-age=oops",
            "max-age=+5",
            "max-age=",
            r#"max-age="""#,
            r#"max-age=""5"""#,
            r#"max-age="5"suffix"#,
            r#"note="unterminated, max-age=60"#,
            r#"note="trailing\"#,
            "max-age=18446744073709551616",
        ] {
            assert!(CacheControl::parse([field]).is_none(), "{field}");
        }
        assert!(CacheControl::parse([r#"note="first"#, r#"last", max-age=60"#]).is_none());
    }
}
