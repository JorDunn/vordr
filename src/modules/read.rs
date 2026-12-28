//! Settings of a shared table that can also be "not read yet".

use serde::de::DeserializeOwned;

/// The settings of one table, or the news that they could not be read yet.
///
/// `Config::load` gives the default settings for a broken file. Followed from
/// there, a file that is mended and then sets nothing would be no change, and
/// nobody would hear that it can be read now. `Unread` is equal to nothing that
/// can be in the file, so every first good read is a change.
#[derive(Debug, Clone, PartialEq)]
pub enum Read<T> {
    Unread,
    Good(T),
}

/// What a file without the table gives.
impl<T: Default> Default for Read<T> {
    fn default() -> Self {
        Read::Good(T::default())
    }
}

impl<'de, T: DeserializeOwned> serde::Deserialize<'de> for Read<T> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        T::deserialize(deserializer).map(Read::Good)
    }
}
