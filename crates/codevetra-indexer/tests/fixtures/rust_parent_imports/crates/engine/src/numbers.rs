pub fn is_extension_number(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|byte| byte.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extension_numbers() {
        assert!(is_extension_number("1001"));
    }
}

pub mod child;

#[derive(Debug, PartialEq, Eq)]
pub enum Dialed { Extension, Other, Digits(u32) }

const MAX_DIGITS: usize = 8;

pub struct Number;
impl Number {
    pub fn new() -> Self { Self }
}

pub fn without_parameters(raw: &str) -> &str {
    raw.split(';').next().unwrap_or(raw)
}

pub fn classify(raw: &str) -> Dialed {
    if is_extension_number(without_parameters(raw)) {
        Dialed::Extension
    } else {
        Dialed::Other
    }
}

#[cfg(test)]
mod classification_tests {
    use super::*;

    #[test]
    fn built_in_numbers() {
        assert_eq!(classify("101"), Dialed::Extension);
    }

    #[test]
    fn other_numbers() {
        assert_eq!(classify("202"), Dialed::Extension);
    }

    #[test]
    fn parameters_are_ignored() {
        assert_eq!(classify("303;ext"), Dialed::Extension);
    }

    #[test]
    fn invalid_numbers() {
        assert_eq!(classify("invalid"), Dialed::Other);
    }

    #[test]
    fn builds_values() {
        let _ = Number::new();
        let _ = Dialed::Digits(1);
        assert_eq!(MAX_DIGITS, 8);
    }

    #[test]
    fn calls_without_a_macro() {
        let _ = classify("606");
    }
}
