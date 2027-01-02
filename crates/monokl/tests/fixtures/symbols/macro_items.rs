cfg_rt! {
    /// Spawns a task.
    pub fn spawn() -> u32 {
        1
    }
}

cfg_net! {
    cfg_rt! {
        pub struct Listener {
            port: u16,
        }
    }
}

impl Listener {
    cfg_rt! {
        pub fn accept(&self) -> u16 {
            self.port
        }
    }
}

pin_project! {
    pub struct Pinned<F> {
        #[pin]
        future: F,
    }
}

lazy_static! {
    static ref NOT_ITEMS: u8 = 2;
}

const_assert!(1 < 2);

fn calls() -> Vec<u32> {
    println!("{}", spawn());
    vec![1, 2]
}
