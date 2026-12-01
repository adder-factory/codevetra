pub mod numbers;
pub use numbers::{classify, Dialed};

pub mod catalog {
    pub fn classify(_: &str) -> bool { false }
    pub fn catalog_only() -> usize { 3 }
}
