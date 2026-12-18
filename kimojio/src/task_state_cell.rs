// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! `TaskStateCell` allows one mutable borrow of the thread-local `TaskState`
//! at a time. The runtime releases its borrow before running user code that
//! can re-enter the runtime.
//!
//! A destructor can still wake a task or notify another runtime while the
//! state is borrowed. `try_borrow_mut` must detect this even in release
//! builds so a local wake can be queued and a peer notification can fall
//! back to eventfd without creating a second mutable reference.

use std::ops::{Deref, DerefMut};

use crate::task::TaskState;

pub struct TaskStateCell {
    cell: std::cell::UnsafeCell<TaskState>,
    borrowed: std::cell::Cell<bool>,
}

impl TaskStateCell {
    pub fn new(value: TaskState) -> Self {
        Self {
            cell: std::cell::UnsafeCell::new(value),
            borrowed: std::cell::Cell::new(false),
        }
    }

    #[inline(always)]
    pub fn borrow_mut(&self) -> TaskStateCellRef<'_> {
        self.try_borrow_mut()
            .expect("TaskStateCell borrowed recursively")
    }

    #[inline(always)]
    pub(crate) fn try_borrow_mut(&self) -> Option<TaskStateCellRef<'_>> {
        if self.borrowed.replace(true) {
            return None;
        }
        // SAFETY: Only the guard that acquired the borrow can clear it.
        let value_ref = unsafe { &mut *self.cell.get() };
        Some(TaskStateCellRef {
            value: self,
            value_ref,
        })
    }
}

pub struct TaskStateCellRef<'a> {
    value: &'a TaskStateCell,
    value_ref: &'a mut TaskState,
}

impl<'a> TaskStateCellRef<'a> {
    /// Release the borrow while `f` runs so it can re-enter the runtime.
    pub fn with_borrow_released<T>(self, f: impl FnOnce() -> T) -> (Self, T) {
        let cell = self.into_inner();
        let result = f();
        (cell.borrow_mut(), result)
    }

    pub fn into_inner(self) -> &'a TaskStateCell {
        self.value
    }
}

impl Deref for TaskStateCellRef<'_> {
    type Target = TaskState;

    fn deref(&self) -> &Self::Target {
        self.value_ref
    }
}

impl DerefMut for TaskStateCellRef<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.value_ref
    }
}

impl Drop for TaskStateCellRef<'_> {
    #[inline(always)]
    fn drop(&mut self) {
        self.value.borrowed.set(false);
    }
}
