//! Who this machine is to others, and who may connect to it: the key pair it is known by,
//! which is kept in the program's state, and the setting `access` (`bridge.capnp`).

use alloc::vec::Vec;

use capnp::traits::HasTypeId;
use sap_interfaces::rpc::{random, ref_, storage_account};
use sap_process::process_slot;
use sap_random::Generator;
use sap_rpc::{Error, Object, Window};
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::println;
use sap_rt::slots::OwnedSlot;
use sap_secure::{KeyPair, PublicKey, Secure};

use crate::components::bridge_capnp::bridge_bootstrap::access;
use crate::components::bridge_capnp::bridge_state;

/// The type id of what the state's root has.
const STATE_TYPE: u64 = bridge_state::Reader::TYPE_ID;

/// The machine, as others know it.
pub struct Identity {
    key: KeyPair,
    /// For a new secret of each connection.
    random: Generator,
    access: Access,
    state: Option<State>,
}

/// Who may connect.
enum Access {
    /// The owner, once there is one.
    Owner(Option<PublicKey>),
    Anybody,
    Keys(Vec<PublicKey>),
}

/// The root of the program's state, a `Ref`, and the hash of its value.
struct State {
    root: OwnedSlot,
    hash: Vec<u8>,
}

impl Identity {
    /// The one kept in the storage account `state`, or a new one, which is kept there if
    /// there is that. `random` is where random bytes are from.
    pub fn open(
        random: usize,
        state: Option<usize>,
        access: access::Which<Result<capnp::data_list::Reader, capnp::Error>>,
    ) -> Result<Self, Error> {
        let mut random = Generator::new(seed(random)?);
        let (key, owner, state) = match state {
            Some(account) => {
                let mut state = State::open(account)?;
                let kept = state.read()?;
                let (key, owner) = kept.unwrap_or_else(|| (random.next(), None));
                if kept.is_none() {
                    state.write(&key, None)?;
                }
                (key, owner, Some(state))
            }
            None => (random.next(), None, None),
        };

        let access = match access {
            access::Owner(()) => {
                assert!(state.is_some(), "bridge: an owner, but no state to keep it");
                Access::Owner(owner)
            }
            access::Anybody(()) => Access::Anybody,
            access::Keys(keys) => {
                let keys = keys.map_err(|_| Error::Malformed)?;
                let keys = keys
                    .iter()
                    .map(|key| public_key(key).ok_or(Error::Malformed));
                Access::Keys(keys.collect::<Result<_, _>>()?)
            }
        };
        Ok(Identity {
            key: KeyPair::new(key),
            random,
            access,
            state,
        })
    }

    pub fn public(&self) -> PublicKey {
        self.key.public()
    }

    /// This end of a new connection that another machine opens.
    pub fn accept(&mut self) -> Secure {
        Secure::accept(&self.key, self.random.next())
    }

    /// Whether the machine with the key `other` may connect. If this one waits for its
    /// owner, that is it now, unless `may_own` says that it can't be.
    ///
    /// Waits for the store then, which never waits for this program.
    pub fn admits(&mut self, other: PublicKey, may_own: bool) -> bool {
        match &mut self.access {
            Access::Anybody => true,
            Access::Keys(keys) => keys.contains(&other),
            Access::Owner(Some(owner)) => *owner == other,
            Access::Owner(None) if !may_own => false,
            Access::Owner(owner @ None) => {
                let state = self.state.as_mut();
                let state = state.expect("bridge: a state for the owner");
                if let Err(error) = state.write(self.key.private(), Some(other)) {
                    println!("the machine's owner can't be kept: {error:?}");
                    return false;
                }
                println!("the machine's owner from now on has the key {other}");
                *owner = Some(other);
                true
            }
        }
    }
}

/// 32 bytes of `random`'s.
fn seed(random: usize) -> Result<[u8; 32], Error> {
    let mut words = [0; MAX_MESSAGE_LENGTH];
    let mut random = random::Client(Object::new(random));
    let reply = random.bytes(&mut words, |mut params, _| params.set_count(32))?;
    let data = reply.get()?.get_data().map_err(|_| Error::Malformed)?;
    data.try_into().map_err(|_| Error::Malformed)
}

fn public_key(data: capnp::Result<&[u8]>) -> Option<PublicKey> {
    Some(PublicKey(data.ok()?.try_into().ok()?))
}

impl State {
    /// The one in the storage account `account`.
    fn open(account: usize) -> Result<Self, Error> {
        let arrives = OwnedSlot::empty().expect("bridge: a slot");
        let mut account = storage_account::Client(Object {
            capability: account,
            window: Window {
                space: process_slot::CNODE,
                first: arrives.number(),
                count: 1,
            },
        });
        let mut words = [0; MAX_MESSAGE_LENGTH];
        let reply = account.root(&mut words, |_, _| ())?;
        let root = reply.get()?.ref_slot(&reply.capabilities());
        Ok(State {
            root: root.and_then(OwnedSlot::take).ok_or(Error::Malformed)?,
            hash: Vec::new(),
        })
    }

    /// The machine's private key and its owner's public one; none if nothing was written
    /// yet.
    fn read(&mut self) -> Result<Option<([u8; 32], Option<PublicKey>)>, Error> {
        let mut words = [0; MAX_MESSAGE_LENGTH];
        let mut root = ref_::Client(Object::new(self.root.number()));
        let reply = root.read(&mut words, |_, _| ())?;
        let results = reply.get()?;
        if !results.has_value() {
            return Ok(None);
        }

        let malformed = |_| Error::Malformed;
        if results.get_type() != STATE_TYPE {
            return Err(Error::Malformed);
        }
        self.hash = results.get_hash().map_err(malformed)?.to_vec();
        let state = results.get_value().get_as::<bridge_state::Reader>();
        let state = state.map_err(malformed)?;
        let key = state.get_key().map_err(malformed)?;
        let key = key.try_into().map_err(|_| Error::Malformed)?;
        let owner = match state.has_owner() {
            true => Some(public_key(state.get_owner()).ok_or(Error::Malformed)?),
            false => None,
        };
        Ok(Some((key, owner)))
    }

    /// Keep these, and return once they are saved.
    fn write(&mut self, key: &[u8; 32], owner: Option<PublicKey>) -> Result<(), Error> {
        let mut words = [0; MAX_MESSAGE_LENGTH];
        let mut root = ref_::Client(Object::new(self.root.number()));
        let reply = root.write(&mut words, |mut params, _| {
            params.set_expected(&self.hash);
            params.set_type(STATE_TYPE);
            let mut state = params.init_value().init_as::<bridge_state::Builder>();
            state.set_key(key);
            if let Some(owner) = owner {
                state.set_owner(&owner.0);
            }
        })?;
        let results = reply.get()?;
        assert!(results.get_written(), "bridge: its state is another's too");
        self.hash = results.get_hash().map_err(|_| Error::Malformed)?.to_vec();
        drop(reply);
        root.save(&mut words, |_, _| ()).map(drop)
    }
}
