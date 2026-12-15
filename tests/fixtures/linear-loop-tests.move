#[test_only]
module 0xaaaa::linear_loop_tests;

use 0xaaaa::linear_loop::route;

public struct Order has store { id: u8 }

fun ids(mut orders: vector<Order>): vector<u8> {
    let mut result = vector[];
    while (!orders.is_empty()) {
        let Order { id } = orders.pop_back();
        result.push_back(id);
    };
    orders.destroy_empty();
    result
}

#[test]
fun all_flags_and_repeated_iterations() {
    let mut orders = vector[];
    let mut flags = vector[];
    let mut id = 0u8;
    while (id < 16) {
        orders.push_back(Order { id });
        flags.push_back(id);
        id = id + 1;
    };
    let (cancelled, deferred, matched) = route(orders, flags);
    assert!(ids(cancelled) == vector[3, 7, 9, 11, 15], 0);
    assert!(ids(deferred) == vector[5, 13], 1);
    assert!(ids(matched) == vector[0, 1, 2, 4, 6, 8, 10, 12, 14], 2);
}

#[test]
fun empty_input() {
    let (cancelled, deferred, matched) = route<Order>(vector[], vector[]);
    cancelled.destroy_empty();
    deferred.destroy_empty();
    matched.destroy_empty();
}
