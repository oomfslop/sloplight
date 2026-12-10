use std::{
    ffi::{c_int, c_void},
    ptr,
    sync::atomic::{AtomicI32, Ordering},
};

use crate::platform_threads::{
    PltBroadcastConditionVariable, PltCond, PltCreateConditionVariable, PltCreateMutex,
    PltDeleteConditionVariable, PltDeleteMutex, PltLockMutex, PltMutex, PltSignalConditionVariable,
    PltUnlockMutex, PltWaitForConditionVariable,
};

pub const LBQ_SUCCESS: c_int = 0;
pub const LBQ_INTERRUPTED: c_int = 1;
pub const LBQ_BOUND_EXCEEDED: c_int = 2;
pub const LBQ_NO_ELEMENT: c_int = 3;
pub const LBQ_USER_WAKE: c_int = 4;

#[repr(C)]
pub struct LinkedBlockingQueueEntry {
    pub flink: *mut LinkedBlockingQueueEntry,
    pub blink: *mut LinkedBlockingQueueEntry,
    pub data: *mut c_void,
}

#[repr(C)]
pub struct LinkedBlockingQueue {
    pub mutex: PltMutex,
    pub cond: PltCond,
    pub head: *mut LinkedBlockingQueueEntry,
    pub tail: *mut LinkedBlockingQueueEntry,
    pub size_bound: c_int,
    pub current_size: AtomicI32,
    pub lifetime_size: c_int,
    pub shutdown: bool,
    pub draining: bool,
    pub pending_user_wake: bool,
}

unsafe fn take_head(queue: *mut LinkedBlockingQueue) -> *mut c_void {
    unsafe {
        let entry = (*queue).head;
        (*queue).head = (*entry).flink;
        (*queue).current_size.fetch_sub(1, Ordering::Release);
        if (*queue).head.is_null() {
            debug_assert!((*queue).current_size.load(Ordering::SeqCst) == 0);
            (*queue).tail = ptr::null_mut();
        } else {
            debug_assert!((*queue).current_size.load(Ordering::SeqCst) != 0);
            (*(*queue).head).blink = ptr::null_mut();
        }
        (*entry).data
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn LbqDestroyLinkedBlockingQueue(
    queue: *mut LinkedBlockingQueue,
) -> *mut LinkedBlockingQueueEntry {
    unsafe {
        debug_assert!((*queue).shutdown || (*queue).draining || (*queue).lifetime_size == 0);

        PltDeleteMutex(&raw mut (*queue).mutex);
        PltDeleteConditionVariable(&raw mut (*queue).cond);

        (*queue).head
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn LbqFlushQueueItems(
    queue: *mut LinkedBlockingQueue,
) -> *mut LinkedBlockingQueueEntry {
    unsafe {
        PltLockMutex(&raw mut (*queue).mutex);

        let head = (*queue).head;
        if head.is_null() {
            debug_assert!((*queue).tail.is_null());
            debug_assert!((*queue).current_size.load(Ordering::SeqCst) == 0);
        } else {
            (*queue).head = ptr::null_mut();
            (*queue).tail = ptr::null_mut();
            (*queue).current_size.store(0, Ordering::Release);
        }

        PltUnlockMutex(&raw mut (*queue).mutex);

        head
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn LbqInitializeLinkedBlockingQueue(
    queue: *mut LinkedBlockingQueue,
    size_bound: c_int,
) -> c_int {
    unsafe {
        queue.write_bytes(0, 1);

        let err = PltCreateMutex(&raw mut (*queue).mutex);
        if err != 0 {
            return err;
        }

        let err = PltCreateConditionVariable(&raw mut (*queue).cond, &raw mut (*queue).mutex);
        if err != 0 {
            PltDeleteMutex(&raw mut (*queue).mutex);
            return err;
        }

        (*queue).size_bound = size_bound;
        (*queue).current_size.store(0, Ordering::Release);

        0
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn LbqSignalQueueShutdown(queue: *mut LinkedBlockingQueue) {
    unsafe {
        PltLockMutex(&raw mut (*queue).mutex);
        (*queue).shutdown = true;
        PltUnlockMutex(&raw mut (*queue).mutex);
        PltBroadcastConditionVariable(&raw mut (*queue).cond);
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn LbqSignalQueueDrain(queue: *mut LinkedBlockingQueue) {
    unsafe {
        PltLockMutex(&raw mut (*queue).mutex);
        (*queue).draining = true;
        PltUnlockMutex(&raw mut (*queue).mutex);
        PltBroadcastConditionVariable(&raw mut (*queue).cond);
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn LbqSignalQueueUserWake(queue: *mut LinkedBlockingQueue) {
    unsafe {
        PltLockMutex(&raw mut (*queue).mutex);
        (*queue).pending_user_wake = true;
        PltUnlockMutex(&raw mut (*queue).mutex);
        PltBroadcastConditionVariable(&raw mut (*queue).cond);
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn LbqGetItemCount(queue: *mut LinkedBlockingQueue) -> c_int {
    unsafe { (*queue).current_size.load(Ordering::Acquire) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn LbqOfferQueueItem(
    queue: *mut LinkedBlockingQueue,
    data: *mut c_void,
    entry: *mut LinkedBlockingQueueEntry,
) -> c_int {
    unsafe {
        (*entry).flink = ptr::null_mut();
        (*entry).data = data;

        PltLockMutex(&raw mut (*queue).mutex);

        if (*queue).shutdown || (*queue).draining {
            PltUnlockMutex(&raw mut (*queue).mutex);
            return LBQ_INTERRUPTED;
        }

        if (*queue).current_size.load(Ordering::SeqCst) == (*queue).size_bound {
            PltUnlockMutex(&raw mut (*queue).mutex);
            return LBQ_BOUND_EXCEEDED;
        }

        if (*queue).head.is_null() {
            debug_assert!((*queue).current_size.load(Ordering::SeqCst) == 0);
            debug_assert!((*queue).tail.is_null());
            (*queue).head = entry;
            (*queue).tail = entry;
            (*entry).blink = ptr::null_mut();
        } else {
            debug_assert!((*queue).current_size.load(Ordering::SeqCst) >= 1);
            (*(*queue).tail).flink = entry;
            (*entry).blink = (*queue).tail;
            (*queue).tail = entry;
        }

        (*queue).current_size.fetch_add(1, Ordering::Release);
        (*queue).lifetime_size = (*queue).lifetime_size.wrapping_add(1);

        PltUnlockMutex(&raw mut (*queue).mutex);
        PltSignalConditionVariable(&raw mut (*queue).cond);

        LBQ_SUCCESS
    }
}

// This must be synchronized with LbqFlushQueueItems by the caller
#[unsafe(no_mangle)]
pub unsafe extern "C" fn LbqPeekQueueElement(
    queue: *mut LinkedBlockingQueue,
    data: *mut *mut c_void,
) -> c_int {
    unsafe {
        PltLockMutex(&raw mut (*queue).mutex);

        let result = if (*queue).shutdown {
            LBQ_INTERRUPTED
        } else if !(*queue).head.is_null() {
            *data = (*(*queue).head).data;
            LBQ_SUCCESS
        } else if (*queue).draining {
            LBQ_INTERRUPTED
        } else {
            LBQ_NO_ELEMENT
        };

        PltUnlockMutex(&raw mut (*queue).mutex);

        result
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn LbqPollQueueElement(
    queue: *mut LinkedBlockingQueue,
    data: *mut *mut c_void,
) -> c_int {
    unsafe {
        PltLockMutex(&raw mut (*queue).mutex);

        let result = if (*queue).shutdown {
            LBQ_INTERRUPTED
        } else if !(*queue).head.is_null() {
            *data = take_head(queue);
            LBQ_SUCCESS
        } else if (*queue).draining {
            LBQ_INTERRUPTED
        } else {
            LBQ_NO_ELEMENT
        };

        PltUnlockMutex(&raw mut (*queue).mutex);

        result
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn LbqWaitForQueueElement(
    queue: *mut LinkedBlockingQueue,
    data: *mut *mut c_void,
) -> c_int {
    unsafe {
        PltLockMutex(&raw mut (*queue).mutex);

        while (*queue).head.is_null()
            && !(*queue).draining
            && !(*queue).shutdown
            && !(*queue).pending_user_wake
        {
            PltWaitForConditionVariable(&raw mut (*queue).cond, &raw mut (*queue).mutex);
        }

        let result = if (*queue).shutdown {
            LBQ_INTERRUPTED
        } else if (*queue).pending_user_wake {
            (*queue).pending_user_wake = false;
            LBQ_USER_WAKE
        } else if (*queue).head.is_null() {
            LBQ_INTERRUPTED
        } else {
            *data = take_head(queue);
            LBQ_SUCCESS
        };

        PltUnlockMutex(&raw mut (*queue).mutex);

        result
    }
}
