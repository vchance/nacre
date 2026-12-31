//! Arbitrary bytes as a device tree, read by every function the kernel and the
//! root task call on one. Nothing may panic or run long, and what is asked for
//! is bounded by the tree's own size.
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    // A walk reads the tree once for each thing it finds, so what it finds is
    // bounded by what the tree can hold.
    let most = data.len() / 4 + 1;
    let mut seen = 0;
    let mut count = |_: usize, _: usize| {
        seen += 1;
        assert!(seen <= most, "more ranges than the tree has words");
    };
    let _ = fdt::size(data);
    fdt::memory(data, &mut count);
    fdt::reserved(data, &mut count);
    fdt::redistributors(data, &mut count);
    let mut devices = 0;
    for compatible in [&[&b"arm,pl011"[..]][..], &[b"arm,pl031", b"arm,pl061"], &[b""]] {
        fdt::devices(data, compatible, |start, size, interrupts| {
            devices += 1;
            assert!(devices <= 3 * most);
            let _ = (start, size);
            assert!(fdt::shared_interrupts(interrupts).count() <= interrupts.len() / 4 + 1);
        });
        fdt::usable_devices(data, compatible, |_, _, _| {});
    }
    let _ = (fdt::uart(data), fdt::console_uart(data), fdt::gic(data), fdt::psci_smc(data));
    let mut cores = 0;
    fdt::cpus(data, |_, _| {
        cores += 1;
        assert!(cores <= most);
    });
    for name in [&b"rng-seed"[..], b"kaslr-seed", b""] {
        let _ = fdt::chosen(data, name);
    }
    // A seed taken out of the tree is gone, and the tree is as long as it was.
    let mut copy = data.to_vec();
    let before = copy.len();
    for name in [&b"rng-seed"[..], b"kaslr-seed"] {
        fdt::remove_chosen(&mut copy, name);
        assert!(fdt::chosen(&copy, name).is_none(), "a seed is left");
    }
    assert_eq!(copy.len(), before);
});
