//! The table of ways to other networks. What is nearby follows from the addresses of the cards and
//! is not in it.

use alloc::vec::Vec;

use super::{
    address::{Block, IpAddr},
    interface::{FOREVER, Origin},
};

/// Most routes, and most of those that routers may add.
const MOST: usize = 1024;
const MOST_FROM_ROUTERS: usize = 64;

/// How much ways that nobody has rated cost. The cheapest one is taken.
pub const COST_DHCP: u32 = 100;
pub const COST_ROUTER: u32 = 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Route {
    /// `0.0.0.0/0` and `::/0` are all other networks.
    pub to: Block,
    /// The router. Without one, those there can be reached directly.
    pub gateway: Option<IpAddr>,
    /// The number of the card.
    pub card: u16,
    /// The own address to use, if somebody has chosen one.
    pub source: Option<IpAddr>,
    pub cost: u32,
    pub origin: Origin,
    pub until: u64,
}

impl Route {
    /// The way to all other networks.
    pub fn default(gateway: IpAddr, card: u16, origin: Origin) -> Self {
        Self {
            to: Block {
                address: gateway.none(),
                prefix: 0,
            },
            gateway: Some(gateway),
            card,
            source: None,
            cost: match origin {
                Origin::Dhcp => COST_DHCP,
                Origin::Router => COST_ROUTER,
                _ => 0,
            },
            origin,
            until: FOREVER,
        }
    }

    /// Whether two entries are about the same way, so that there can be only one of them.
    fn is_like(&self, other: &Self) -> bool {
        let same = self.to == other.to && self.cost == other.cost && self.card == other.card;
        // There can be several routers, of which one is taken while it answers.
        same && (self.origin != Origin::Router || self.gateway == other.gateway)
    }
}

pub struct Routes {
    list: Vec<Route>,
}

impl Routes {
    pub const fn new() -> Self {
        Self { list: Vec::new() }
    }

    pub fn iter(&self) -> impl Iterator<Item = &Route> {
        self.list.iter()
    }

    /// Whether there is one like this already.
    pub fn has_like(&self, route: &Route) -> bool {
        self.list.iter().any(|old| old.is_like(route))
    }

    /// Adds a route, or replaces the one for the same way. Returns whether there was room.
    pub fn set(&mut self, route: Route) -> bool {
        if let Some(old) = self.list.iter_mut().find(|old| old.is_like(&route)) {
            *old = route;
            return true;
        }
        let is_from_router = |route: &Route| route.origin == Origin::Router;
        let count = self.list.iter().filter(|old| is_from_router(old)).count();
        let has_room =
            self.list.len() < MOST && !(is_from_router(&route) && count >= MOST_FROM_ROUTERS);
        if has_room && self.list.try_reserve(1).is_ok() {
            self.list.push(route);
            return true;
        }
        false
    }

    /// Returns how many there were.
    pub fn remove(&mut self, mut is_unwanted: impl FnMut(&Route) -> bool) -> usize {
        let before = self.list.len();
        self.list.retain(|route| !is_unwanted(route));
        before - self.list.len()
    }

    /// Removes those that have ended.
    pub fn check_time(&mut self, now: u64) {
        self.remove(|route| now >= route.until);
    }

    pub fn deadline(&self) -> Option<u64> {
        let ends = self.list.iter().map(|route| route.until);
        ends.filter(|end| *end != FOREVER).min()
    }
}
