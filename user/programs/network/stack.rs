//! TCP/IP over a link, by the library `smoltcp`: its interface to the network, all of its
//! sockets, and the machine's own address, which the network gives it (DHCP) unless it has
//! one already. What the
//! sockets are for is in `tcp` and `names`.

use sap_random::Generator;
use sap_rt::{println, sys};
use smoltcp::iface::{
    Config, Interface, PollIngressSingleResult, PollResult, SocketHandle, SocketSet,
};
use smoltcp::socket::{dhcpv4, dns};
use smoltcp::time::Instant;
use smoltcp::wire::{EthernetAddress, HardwareAddress, IpAddress, IpCidr, Ipv4Cidr};

use crate::link::Link;

/// The clock, as `smoltcp` counts.
#[derive(Clone, Copy)]
pub struct Clock {
    /// Units of the machine's clock in a second.
    hz: u64,
}

const MICROS: u64 = 1_000_000;

impl Clock {
    pub fn new(hz: u64) -> Self {
        Clock { hz }
    }

    pub fn now(self) -> Instant {
        let time = sys::time();
        // Not all at once, which would be more than 64 bits after some weeks.
        let micros = (time / self.hz) * MICROS + (time % self.hz) * MICROS / self.hz;
        Instant::from_micros(micros as i64)
    }

    /// When it is `instant`, in units of the machine's clock.
    pub fn time_of(self, instant: Instant) -> u64 {
        let micros = instant.total_micros().max(0) as u64;
        (micros / MICROS) * self.hz + (micros % MICROS) * self.hz / MICROS
    }
}

pub struct Stack {
    pub interface: Interface,
    pub sockets: SocketSet<'static>,
    /// The one that asks for the machine's address, unless that was given.
    dhcp: Option<SocketHandle>,
    /// For what others aren't to guess.
    pub random: Generator,
    /// The one that asks for the addresses of names.
    pub names: SocketHandle,
}

impl Stack {
    /// A machine on `link` whose Ethernet address is `ethernet`. It has the address `own`, or
    /// asks for one.
    pub fn new(
        link: &mut Link<'_>,
        ethernet: [u8; 6],
        own: Option<Ipv4Cidr>,
        mut random: Generator,
        now: Instant,
    ) -> Self {
        let address = HardwareAddress::Ethernet(EthernetAddress(ethernet));
        let mut config = Config::new(address);
        config.random_seed = u64::from_le_bytes(random.next());
        let interface = Interface::new(config, link, now);

        let mut sockets = SocketSet::new(alloc::vec![]);
        let asks = own.is_none();
        let dhcp = asks.then(|| sockets.add(dhcpv4::Socket::new()));
        let names = sockets.add(dns::Socket::new(&[], alloc::vec![]));
        let mut stack = Stack {
            interface,
            sockets,
            dhcp,
            random,
            names,
        };
        if own.is_some() {
            stack.set_address(own);
        }
        stack
    }

    /// Take the frames that arrived on `link`. After each, `taken` may change the sockets,
    /// for the next.
    pub fn receive(&mut self, link: &mut Link<'_>, now: Instant, mut taken: impl FnMut(&mut Self)) {
        self.interface.poll_maintenance(now);
        loop {
            let sockets = &mut self.sockets;
            let result = self.interface.poll_ingress_single(now, link, sockets);
            if result == PollIngressSingleResult::None {
                break;
            }
            taken(self);
        }
        self.configure();
    }

    /// Give `link` what the sockets have to send.
    pub fn send(&mut self, link: &mut Link<'_>, now: Instant) {
        while !link.is_full()
            && self.interface.poll_egress(now, link, &mut self.sockets) != PollResult::None
        {
        }
    }

    /// Whether the machine has an address.
    pub fn is_configured(&self) -> bool {
        self.interface.ipv4_addr().is_some()
    }

    /// Have the addresses that the network gave the machine, if it said something new.
    fn configure(&mut self) {
        let Some(dhcp) = self.dhcp else {
            return;
        };
        let dhcp = self.sockets.get_mut::<dhcpv4::Socket>(dhcp);
        let (address, router, servers) = match dhcp.poll() {
            None => return,
            Some(dhcpv4::Event::Deconfigured) => (None, None, Default::default()),
            Some(dhcpv4::Event::Configured(config)) => {
                (Some(config.address), config.router, config.dns_servers)
            }
        };

        self.set_address(address);
        let routes = self.interface.routes_mut();
        match router {
            // There is room for it: it is the only one.
            Some(router) => drop(routes.add_default_ipv4_route(router)),
            None => drop(routes.remove_default_ipv4_route()),
        }
        let mut addresses = [IpAddress::v4(0, 0, 0, 0); 4];
        let count = servers.len().min(addresses.len());
        for (to, server) in addresses.iter_mut().zip(&servers) {
            *to = IpAddress::Ipv4(*server);
        }
        let names = self.sockets.get_mut::<dns::Socket>(self.names);
        names.update_servers(&addresses[..count]);
    }

    fn set_address(&mut self, address: Option<Ipv4Cidr>) {
        match address {
            Some(address) => println!("the machine's address is {address}"),
            None if self.is_configured() => println!("the machine has no address any more"),
            None => {}
        }
        self.interface.update_ip_addrs(|addresses| {
            addresses.clear();
            if let Some(address) = address {
                // There is room for one.
                let _ = addresses.push(IpCidr::Ipv4(address));
            }
        });
    }
}
