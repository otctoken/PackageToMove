module 0xaaaa::generics;
public struct Ticket<phantom T> has drop { n: u64 }
public enum Marker<phantom T> has drop { Blank, Data { n: u64 } }

public fun ticket<T>(n: u64): u64 {
    let Ticket { n: k } = Ticket<T> { n };
    k
}

public fun discard<T>(n: u64) {
    let _ = Ticket<vector<T>> { n };
    let _ = Marker<T>::Data { n };
    let _ = (Marker::Blank: Marker<T>);
}

public fun marker<T>(n: u64): u64 {
    match (Marker<T>::Data { n }) {
        Marker::Data { n: k } => k,
        Marker::Blank => abort 19,
    }
}

public fun vectors<T>() {
    std::vector::destroy_empty(vector<T>[]);
    std::vector::destroy_empty(vector<Ticket<T>>[]);
}

public fun lit_first(n: u64): bool { 10 < n }

public struct Holder { n: u64 }
fun read(value: &u64, key: u64): u64 { *value + key }
fun key(n: u64): u64 { n + 1 }

public fun ordered(h: &Holder, n: u64): u64 {
    read(&h.n, key(n))
}
