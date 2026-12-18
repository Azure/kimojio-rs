// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! TaskStateCell is a special case of RefCell for the very specific case of
//! TaskState.  To get good performance from the innermost loop of the
//! uringruntime we can not afford the runtime refcounting of RefCell. This
//! wrapper relies on the uringruntime code to very carefully make sure that
//! the mutable borrow held by the main loop is suspended using into_inner
//! any time that task code might need to mutably borrow task_state.
//!
//! A remote sender can run during a destructor with TaskState already borrowed.
//! Keep the borrow bit in release builds so it can fall back to eventfd.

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
