//! Not built yet: every call is refused. (The tests of `tests/review_pr.rs` are shown failing on this before the record is built.)

use super::ReviewError;
use serde_json::{Map, Value};

pub enum Outcome {
    Done { link: String, t: f64 },
    Failed { reason: String, t: f64 },
}

pub struct Store;

fn not_built<T>() -> Result<T, ReviewError> {
    Err(ReviewError::new(501, "the review record is not built"))
}

impl Store {
    pub fn of(_ctx: &crate::cli::ctx::Ctx) -> Store {
        Store
    }
    pub fn configured(&self) -> bool {
        false
    }
    pub fn list(&self) -> Result<Value, ReviewError> {
        not_built()
    }
    pub fn view(&self, _name: &str) -> Result<Value, ReviewError> {
        not_built()
    }
    pub fn decide(&self, _name: &str, _body: &Map<String, Value>, _now: f64) -> Result<Value, ReviewError> {
        not_built()
    }
    pub fn go(&self, _name: &str, _shown: Option<&str>, _now: f64) -> Result<Value, ReviewError> {
        not_built()
    }
    pub fn confirm_force(&self, _name: &str, _shown: Option<&str>, _now: f64) -> Result<Value, ReviewError> {
        not_built()
    }
    pub fn sent(&self, _name: &str) -> Result<Result<Value, String>, ReviewError> {
        not_built()
    }
    pub fn outcome(&self, _name: &str, _n: usize, _outcome: Outcome) -> Result<(), ReviewError> {
        not_built()
    }
    pub fn files_stamp(&self) -> Result<String, String> {
        Err("the review record is not built".into())
    }
    pub fn records_stamp(&self) -> Result<String, String> {
        Err("the review record is not built".into())
    }
}
