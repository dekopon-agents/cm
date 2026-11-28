use cm::attention::{Evidence, Github};

pub struct Fixture(pub Evidence);
impl Github for Fixture {
    fn observe(&self, _: &str) -> Evidence {
        self.0.clone()
    }
}
