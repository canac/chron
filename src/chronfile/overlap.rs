use serde::Deserialize;

/// What a scheduled job does when its schedule elapses while a run is still active
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub enum Overlap {
    /// Kill the active run and start the new one
    #[default]
    Kill,
    /// Let the active run finish and drop the new one
    Skip,
}
