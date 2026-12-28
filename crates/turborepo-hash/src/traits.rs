use crate::{Error, HashableMessage};

pub trait TurboHash: HashableMessage {
    fn try_hash(self) -> Result<String, Error>;
    fn hash(self) -> String;
}

impl<T> TurboHash for T
where
    T: HashableMessage,
{
    fn try_hash(self) -> Result<String, Error> {
        let bytes = self.canonical_bytes()?;

        let out = xxhash_rust::xxh64::xxh64(&bytes, 0);

        Ok(hex::encode(out.to_be_bytes()))
    }

    fn hash(self) -> String {
        self.try_hash()
            .unwrap_or_else(|err| panic!("failed to calculate Turbo hash: {err}"))
    }
}
