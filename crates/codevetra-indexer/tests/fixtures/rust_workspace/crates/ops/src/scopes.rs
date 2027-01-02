use clock::fs::lookup_error::deadline;

pub struct Cloud;
impl Cloud {
    pub fn readback(&self, value: u32) -> u32 {
        value
    }

    pub fn measure(&self) -> u32 {
        let readback = || 1;
        self.readback(readback())
    }
}
impl facade::services::Target for Cloud {}

pub fn block() -> u32 {
    let first = deadline();
    {
        let deadline = || 7;
        let _ = deadline();
    }
    first + deadline()
}

pub fn otherwise(callback: Option<fn() -> u32>) -> u32 {
    if let Some(deadline) = callback {
        deadline()
    } else {
        deadline()
    }
}
