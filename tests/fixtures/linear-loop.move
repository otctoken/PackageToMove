module 0xaaaa::linear_loop;

// No abilities on T. Every pop must transfer the value exactly once.
// Bits in each flag denote linked, missing, on cooldown and invalid.
public fun route<T>(mut orders: vector<T>, mut flags: vector<u8>): (vector<T>, vector<T>, vector<T>) {
    let mut cancelled = vector[];
    let mut deferred = vector[];
    let mut matched = vector[];
    while (!orders.is_empty()) {
        let order = orders.pop_back();
        let flag = flags.pop_back();
        if ((flag & 1) != 0) {
            if ((flag & 2) != 0) {
                cancelled.push_back(order);
                continue
            };
            if ((flag & 4) != 0) {
                deferred.push_back(order);
                continue
            };
            if ((flag & 8) != 0) {
                cancelled.push_back(order);
                continue
            }
        };
        matched.push_back(order)
    };
    orders.destroy_empty();
    flags.destroy_empty();
    (cancelled, deferred, matched)
}
