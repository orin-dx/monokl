pub struct Ledger {
    total: u64,
}

impl Ledger {
    pub const LIMIT: u64 = 100;

    pub fn total(&self) -> u64 { self.total }

    pub fn add(&mut self, amount: u64) {
        self.total += amount; }

    pub fn reset(&mut self) {
        self.total = 0;
        self.log();
    }
}

pub trait Store {
    type Key;
    fn get(&self, key: Self::Key) -> Option<u64>;
    fn has(&self, key: Self::Key) -> bool { self.get(key).is_some() }
}

pub mod audit {
    pub fn check() -> bool {
        true
    }

    pub mod deep {
        pub struct Entry;

        impl Entry {
            pub fn id(&self) -> u32 { 0 }
        }
    }
}

#[cfg(test)]
mod tests {
    impl super::Ledger {
        const SEED: u64 = 1;
    }
}
