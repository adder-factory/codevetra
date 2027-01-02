mod scopes;

use scopes::Cloud;

pub trait Timer {
    fn deadline(&self) -> u32;
}

pub fn method(timer: &impl Timer) -> u32 {
    timer.deadline()
}

pub fn renamed() -> u32 {
    clock::fs::lookup_error::deadline()
}

pub fn local(cloud: Cloud) -> u32 {
    let deadline = || 5;
    cloud.readback(deadline())
}

pub fn pointer(callback: fn() -> u32) -> u32 {
    let deadline: fn() -> u32 = callback;
    deadline()
}

pub fn parameter(deadline: fn() -> u32) -> u32 {
    deadline()
}

pub fn nested() -> u32 {
    let deadline = || 5;
    let nested = || deadline();
    nested()
}

pub fn in_closure(callback: fn() -> u32) -> u32 {
    let run = |deadline: fn() -> u32| deadline();
    run(callback)
}

pub fn in_arm(callback: Option<fn() -> u32>) -> u32 {
    match callback {
        Some(deadline) => deadline(),
        None => 0,
    }
}

pub fn conditional(callback: Option<fn() -> u32>) -> u32 {
    if let Some(deadline) = callback {
        deadline()
    } else {
        0
    }
}

pub fn guarded(callback: Option<fn() -> u32>) -> u32 {
    match callback {
        Some(deadline) if deadline() > 0 => deadline(),
        _ => 0,
    }
}
