mod fs;

pub struct AppState;

use feature::Anchor;

pub fn imported() -> Anchor {
    Anchor::Symbol(1)
}

pub fn direct() -> Anchor {
    feature::services::Anchor::Symbol(2)
}
