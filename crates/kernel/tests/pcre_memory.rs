// Copyright (C) 2026 Ryan Daum <ryan.daum@gmail.com> This program is free
// software: you can redistribute it and/or modify it under the terms of the GNU
// Affero General Public License as published by the Free Software Foundation,
// version 3.
//
// This program is distributed in the hope that it will be useful, but WITHOUT
// ANY WARRANTY; without even the implied warranty of MERCHANTABILITY or FITNESS
// FOR A PARTICULAR PURPOSE. See the GNU Affero General Public License for more
// details.
//
// You should have received a copy of the GNU Affero General Public License along
// with this program. If not, see <https://www.gnu.org/licenses/>.

//! Count live Rust allocations in this test binary only. Oniguruma uses its own allocator.

use moor_common::{
    model::{ResolvedVerb, VerbArgsSpec},
    util::BitEnum,
};
use moor_compiler::{BuiltinId, offset_for_builtin};
use moor_kernel::{
    config::FeaturesConfig,
    testing::vm_test_utils::benchmark_builtin_direct_function,
    vm::{builtins::BuiltinRegistry, vm_host::VmHost},
};
use moor_var::{List, SYSTEM_OBJECT, Symbol, program::ProgramType, v_empty_str, v_obj, v_str};
use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
    time::Duration,
};

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

struct CountingAllocator;

thread_local! {
    static LIVE: Cell<usize> = const { Cell::new(0) };
    static PEAK: Cell<usize> = const { Cell::new(0) };
}

// SAFETY: Forward each request to System unchanged. The counters use only constant-initialized
// thread-local integers, so recording an allocation cannot allocate or take a lock.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            let live = LIVE.get().saturating_add(layout.size());
            LIVE.set(live);
            PEAK.set(PEAK.get().max(live));
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.set(LIVE.get().saturating_sub(layout.size()));
        unsafe { System.dealloc(ptr, layout) };
    }
}

#[test]
fn pcre_replace_deleting_matches_uses_constant_scratch_space() {
    let mut host = VmHost::new(0, 20, 60_000, Duration::from_secs(5));
    // The direct builtin harness needs a MOO frame to receive the return value.
    host.start_call_method_verb(
        0,
        ResolvedVerb::new(
            Default::default(),
            SYSTEM_OBJECT,
            SYSTEM_OBJECT,
            BitEnum::new(),
            VerbArgsSpec::this_none_this(),
        ),
        Symbol::mk("test"),
        v_obj(SYSTEM_OBJECT),
        SYSTEM_OBJECT,
        List::mk_list(&[]),
        v_obj(SYSTEM_OBJECT),
        v_empty_str(),
        BitEnum::new(),
        ProgramType::MooR(Default::default()),
    );
    let builtins = BuiltinRegistry::new();
    let config = FeaturesConfig::default();
    let builtin = BuiltinId(offset_for_builtin("pcre_replace") as u16);
    let mut peak_bytes = |count| {
        // Exclude the input. Deleting every match makes the output empty in both cases.
        let args = List::mk_list(&[v_str(&"a".repeat(count)), v_str("s/(a)//g")]);
        let start = LIVE.get();
        PEAK.set(start);
        benchmark_builtin_direct_function(&mut host, &builtins, &config, builtin, &args, 1);
        PEAK.get() - start
    };

    peak_bytes(1); // Warm the pattern cache and the VM stack.
    let small = peak_bytes(64);
    let large = peak_bytes(4096);
    eprintln!("Peak Rust scratch bytes: 64 matches = {small}, 4096 matches = {large}");
    // Allow small fixed costs across platforms. Even one saved byte per hit exceeds this.
    assert!(
        large <= small + 1024,
        "peak scratch bytes grew from {small} to {large}"
    );
}
