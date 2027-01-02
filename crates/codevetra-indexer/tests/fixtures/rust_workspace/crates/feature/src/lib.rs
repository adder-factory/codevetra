pub mod services;
pub use services::Services;

mod auth {
    pub struct Actor;
    pub struct Permission;
}

struct DefaultTarget;
impl crate::services::Target for DefaultTarget {}

mod regular {
    use crate::{
        auth::{Actor, Permission},
        services::Services,
    };
    pub struct Regular(Actor, Permission);
    impl Services for Regular {}
}

#[cfg(test)]
mod tests {
    use crate::{
        auth::{Actor, Permission},
        services::Services,
    };
    struct Accepting(Actor, Permission);
    impl Services for Accepting {}
}

#[cfg(test)]
mod simple {
    use crate::services::Services;
    struct Simple;
    impl Services for Simple {}
}

pub use services::Anchor;
