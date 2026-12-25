//! The farm tag secret: a random key the members share, signed by the admin that made it. A
//! machine's announcement carries a tag made with it, so members recognize each other's
//! announcements and nobody else can link them to a farm.

use crate::farm::members::{FarmId, View};
use crate::net::identity::{Identity, PublicKey, verify};
use serde::{Deserialize, Serialize};

/// The farm's tag secret at `epoch`, signed by admin `by`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct FarmSecret {
    pub farm: FarmId,
    pub epoch: u64,
    pub key: [u8; 32],
    pub by: PublicKey,
    #[serde(with = "serde_big_array")]
    pub sig: [u8; 64],
}

mod serde_big_array {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(v: &[u8; 64], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_bytes(v)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<[u8; 64], D::Error> {
        let v: Vec<u8> = Vec::deserialize(d)?;
        v.try_into()
            .map_err(|_| serde::de::Error::custom("a signature is 64 bytes"))
    }
}

/// What a secret's signature covers.
fn signed_text(farm: &FarmId, epoch: u64, key: &[u8; 32]) -> Vec<u8> {
    let mut t = b"mmrc farm secret v1\0".to_vec();
    t.extend_from_slice(farm);
    t.extend_from_slice(&epoch.to_be_bytes());
    t.extend_from_slice(key);
    t
}

impl FarmSecret {
    /// A new random secret for `farm` at `epoch`, signed by `me`.
    pub fn make(me: &Identity, farm: FarmId, epoch: u64) -> FarmSecret {
        let mut key = [0u8; 32];
        getrandom::getrandom(&mut key).expect("the OS random source");
        FarmSecret {
            farm,
            epoch,
            key,
            by: me.public(),
            sig: me.sign(&signed_text(&farm, epoch, &key)),
        }
    }

    /// Whether it belongs to `farm`, its signature holds and its signer is an admin in `view`.
    pub fn valid(&self, farm: &FarmId, view: &View) -> bool {
        self.farm == *farm
            && view.is_admin(&self.by)
            && verify(
                &self.by,
                &signed_text(&self.farm, self.epoch, &self.key),
                &self.sig,
            )
    }

    /// Whether it wins over `other`: a later epoch, or at one epoch the larger hash of its key.
    pub fn beats(&self, other: &FarmSecret) -> bool {
        (self.epoch, blake3::hash(&self.key).as_bytes())
            > (other.epoch, blake3::hash(&other.key).as_bytes())
    }

    /// What two machines compare to see whether they hold the same secret.
    pub fn digest(&self) -> [u8; 32] {
        let mut h = blake3::Hasher::new();
        h.update(b"mmrc farm secret digest v1\0");
        h.update(&self.epoch.to_be_bytes());
        h.update(&self.key);
        *h.finalize().as_bytes()
    }

    /// The tag an announcement with `nonce` carries.
    pub fn tag(&self, nonce: &[u8; 16]) -> [u8; 16] {
        tag(&self.key, nonce)
    }
}

/// The tag of `nonce` under `key`.
pub fn tag(key: &[u8; 32], nonce: &[u8; 16]) -> [u8; 16] {
    let mut h = blake3::Hasher::new_keyed(key);
    h.update(b"mmrc farm tag v1\0");
    h.update(nonce);
    let mut out = [0u8; 16];
    out.copy_from_slice(&h.finalize().as_bytes()[..16]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::farm::members::{Body, How, Records, Role};

    #[test]
    fn secrets_verify_only_from_admins_of_the_farm() {
        let founder = Identity::generate();
        let worker = Identity::generate();
        let mut farm = Records::found(&founder, "a");
        farm.add_own(
            &founder,
            Body::Member {
                key: worker.public(),
                role: Role::Worker,
                how: How::Code,
            },
        );
        let view = farm.view();
        let id = farm.farm;
        let s = FarmSecret::make(&founder, id, 1);
        assert!(s.valid(&id, &view));
        assert!(!s.valid(&[9; 32], &view));
        let mut forged = s.clone();
        forged.key[0] ^= 1;
        assert!(!forged.valid(&id, &view));
        assert!(!FarmSecret::make(&worker, id, 2).valid(&id, &view));
    }

    #[test]
    fn later_epochs_win_and_ties_break_one_way() {
        let me = Identity::generate();
        let a = FarmSecret::make(&me, [1; 32], 1);
        let b = FarmSecret::make(&me, [1; 32], 2);
        assert!(b.beats(&a));
        assert!(!a.beats(&b));
        let c = FarmSecret::make(&me, [1; 32], 2);
        assert!(b.beats(&c) != c.beats(&b));
        assert!(!b.beats(&b));
    }

    #[test]
    fn tags_match_only_under_the_same_key_and_nonce() {
        let me = Identity::generate();
        let s = FarmSecret::make(&me, [1; 32], 1);
        let other = FarmSecret::make(&me, [1; 32], 1);
        assert_eq!(s.tag(&[3; 16]), s.tag(&[3; 16]));
        assert_ne!(s.tag(&[3; 16]), s.tag(&[4; 16]));
        assert_ne!(s.tag(&[3; 16]), other.tag(&[3; 16]));
    }
}
