pub fn lookup(result: Result<u32, ()>) -> u32 {
    match result {
        Ok(value) => value,
        Err(_) => core_crate::fs::lookup_error::deadline(),
    }
}

pub struct SelectedTarget<'a>(&'a str);
impl feature::services::Target for SelectedTarget<'_> {}
impl feature::Services for crate::AppState {}
