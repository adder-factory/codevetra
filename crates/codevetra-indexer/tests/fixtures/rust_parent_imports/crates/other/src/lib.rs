pub fn classify(_: &str) -> bool { false }
pub fn is_extension_number(_: &str) -> bool { false }
pub fn without_parameters(_: &str) -> &str { "" }
pub const MAX_DIGITS: usize = 2;
pub enum Dialed { Extension, Other }
pub struct Number;
impl Number {
    pub fn new() -> Self { Self }
}
pub fn catalog_only() -> usize { 2 }
pub fn child_only() -> usize { 2 }
