pub mod cm;
pub mod cm_mark;
pub mod ct;
pub mod cu;
pub mod hw;

pub fn candidates() -> [&'static super::contract::Contract; 5] {
    [&cu::BASE, &cm::BASE, &cm_mark::BASE, &ct::BASE, &hw::BASE]
}
