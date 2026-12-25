//! Generates Rust from this program's component schema (`primes.capnp`).

fn main() {
    sap_bindings::components(&["primes"]);
}
