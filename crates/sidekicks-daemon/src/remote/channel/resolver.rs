//! Use snow's ring acceleration and X25519 resolver. Signal a failed agreement on an
//! all-zero result as `WebCrypto` does. Retire the held keys when snow drops each primitive.

use snow::Error;
use snow::params::{CipherChoice, DHChoice, HashChoice};
use snow::resolvers::{CryptoResolver, DefaultResolver, RingResolver};
use snow::types::{Cipher, Dh, Hash, Random};
use subtle::ConstantTimeEq;

pub(super) struct Resolver;

struct Agreement(Box<dyn Dh>);
struct ChannelCipher(Box<dyn Cipher>);

impl CryptoResolver for Resolver {
    fn resolve_rng(&self) -> Option<Box<dyn Random>> {
        RingResolver.resolve_rng()
    }

    fn resolve_dh(&self, choice: &DHChoice) -> Option<Box<dyn Dh>> {
        if *choice != DHChoice::Curve25519 {
            return None;
        }
        Some(Box::new(Agreement(DefaultResolver.resolve_dh(choice)?)))
    }

    fn resolve_hash(&self, choice: &HashChoice) -> Option<Box<dyn Hash>> {
        RingResolver.resolve_hash(choice)
    }

    fn resolve_cipher(&self, choice: &CipherChoice) -> Option<Box<dyn Cipher>> {
        Some(Box::new(ChannelCipher(
            RingResolver.resolve_cipher(choice)?,
        )))
    }
}

impl Dh for Agreement {
    fn name(&self) -> &'static str {
        self.0.name()
    }

    fn pub_len(&self) -> usize {
        self.0.pub_len()
    }

    fn priv_len(&self) -> usize {
        self.0.priv_len()
    }

    fn set(&mut self, private: &[u8]) {
        self.0.set(private);
    }

    fn generate(&mut self, random: &mut dyn Random) -> Result<(), Error> {
        self.0.generate(random)
    }

    fn pubkey(&self) -> &[u8] {
        self.0.pubkey()
    }

    fn privkey(&self) -> &[u8] {
        self.0.privkey()
    }

    fn dh(&self, public: &[u8], out: &mut [u8]) -> Result<(), Error> {
        self.0.dh(public, out)?;
        if bool::from(out[..self.dh_len()].ct_eq(&[0; 32])) {
            return Err(Error::Dh);
        }
        Ok(())
    }
}

impl Drop for Agreement {
    fn drop(&mut self) {
        self.0.set(&[0; 32]);
    }
}

impl Cipher for ChannelCipher {
    fn name(&self) -> &'static str {
        self.0.name()
    }

    fn set(&mut self, key: &[u8; 32]) {
        self.0.set(key);
    }

    fn encrypt(&self, nonce: u64, data: &[u8], text: &[u8], out: &mut [u8]) -> usize {
        self.0.encrypt(nonce, data, text, out)
    }

    fn decrypt(
        &self,
        nonce: u64,
        data: &[u8],
        text: &[u8],
        out: &mut [u8],
    ) -> Result<usize, Error> {
        self.0.decrypt(nonce, data, text, out)
    }
}

impl Drop for ChannelCipher {
    fn drop(&mut self) {
        // Replace both handshake and transport keys through the library. Other internal
        // temporary storage belongs to snow and ring and is not exposed to this caller.
        self.0.set(&[0; 32]);
    }
}
