# Use-after-free when a request handler sends a destructor event on an object it created

Affects `wayland-backend` 0.3.15, `sys` server backend (`use_system_lib`). Found while
implementing `wp_color_management_v1` in Smithay.

## Summary

`resource_dispatcher` assigns a newly created object's data *after* the request callback
returns. If the callback sends a destructor **event** on that new object, libwayland destroys
the resource immediately and frees its `ResourceUserData`, so the later assignment writes
through a dangling pointer.

## Mechanism

`sys/server_impl/mod.rs`, `resource_dispatcher`:

```rust
let ret = HANDLE.with(|…| udata.data.clone().request(…));   // user callback runs here

match (created, ret) {
    (Some((_, child_udata_ptr)), Some(child_data)) => unsafe {
        (*child_udata_ptr).data = child_data;               // ← child may already be freed
    },
    …
}
```

Sending a destructor event goes straight to `wl_resource_destroy`:

```rust
if message_desc.is_destructor {
    PENDING_DESTRUCTORS.set(…, || unsafe {
        ffi_dispatch!(wayland_server_handle(), wl_resource_destroy, id.ptr);
    });
}
```

`wl_resource_destroy` invokes `resource_destructor`, which frees the `Box<ResourceUserData>`
that `child_udata_ptr` points at. Control then returns to the match above and writes into it.

## Reproducer

Any protocol with a destructor event on a just-created object. The real case:

```
wp_image_description_v1.get_information(new_id wp_image_description_info_v1)
```

`wp_image_description_info_v1.done` is `type="destructor"`, and the natural implementation
sends the info events plus `done` from the `get_information` handler:

```rust
let info = data_init.init(information, GlobalData);
emit_description_info(&info, &description);
info.done();     // destroys `info`, frees its user data
```                // → SIGSEGV after the handler returns

Observed crash — `si_addr = 0x0`, faulting instruction `lock decq (%rax)` with `rax = 0`,
i.e. an atomic refcount decrement on the null `Arc` left behind:

```
#0 core::sync::atomic::atomic_sub
#2 alloc::sync::Arc<dyn ObjectData<…>>::drop
#4 wayland_backend::sys::server_impl::resource_dispatcher   at sys/server_impl/mod.rs:1651
#5 wl_closure_dispatch                                      (libwayland-server.so.0)
```

## Suggested fix

Assign the child's object data *before* invoking the callback, so the destructor path frees
an already-initialised allocation. Failing that, check the child's `alive` flag before the
assignment, mirroring the existing `(Some(child_id), None)` arm which already tolerates a
dead child:

```rust
(Some((child_id, child_udata_ptr)), Some(child_data)) => {
    if child_id.alive.load(Ordering::Acquire) {
        unsafe { (*child_udata_ptr).data = child_data };
    }
}
```

## Workaround in Smithay

`ColorManagementState` queues the info objects and emits their events from
`flush_pending_info()`, which the compositor calls once per event-loop iteration after
dispatching clients — after the callback has returned. See
`src/wayland/color_management/mod.rs`.

The cost is an API obligation on compositors: one that forgets the call leaves clients
waiting forever for information they requested.
