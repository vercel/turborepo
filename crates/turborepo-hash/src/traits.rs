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
        let out = self.try_hash_u64()?;

        Ok(hex::encode(out.to_be_bytes()))
    }

    fn hash(self) -> String {
        self.try_hash()
            .unwrap_or_else(|err| panic!("failed to calculate Turbo hash: {err}"))
    }
}
