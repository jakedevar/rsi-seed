use rsid_store_ext::store_ext;

pub struct Example;

#[store_ext(ExampleStore)]
impl Example {
    pub const LIMIT: u32 = 3;

    /// Public methods can call methods on the generated internal trait.
    pub fn read(&self, id: u32) -> u32 {
        self.helper(id) + self.crate_helper()
    }

    fn helper(&self, mut id: u32) -> u32 {
        id += 1;
        id
    }

    pub(crate) fn crate_helper(&self) -> u32 {
        Self::LIMIT
    }

    #[cfg(test)]
    fn replay(&self, (a, b): (u8, u8)) -> u8 {
        a + b
    }
}

// This block exercises a shared cfg on every internal item, including a cfg
// that is false: the generated internal trait and impl must also be gated.
#[store_ext(GatedStore)]
impl Example {
    pub fn active(&self) -> bool {
        true
    }

    #[cfg(any())]
    fn disabled(&self) {}
}

#[store_ext(PublicOnlyStore)]
impl Example {
    pub fn public_only(&self) -> u32 {
        Self::LIMIT
    }
}

#[test]
fn generated_traits_preserve_methods_constants_and_gates() {
    let example = Example;
    assert_eq!(example.read(4), 8);
    assert_eq!(example.replay((2, 3)), 5);
    assert!(example.active());
    assert_eq!(example.public_only(), 3);
    assert_eq!(<Example as ExampleStore>::LIMIT, 3);
}
