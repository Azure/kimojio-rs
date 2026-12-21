// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::rc::Rc;

use rustix::io_uring::io_uring_user_data;

use crate::Completion;

// Odd tokens cannot collide with an aligned Completion pointer or zero.
const _: () = assert!(align_of::<Completion>() >= 2);
const INCOMING_MESSAGE: u64 = 1;
const EVENT_FD: u64 = 3;
const OUTGOING_MESSAGE: u64 = 5;

/// A submitted I/O operation transfers one strong reference to its CQE.
/// Notifications, linked timeouts and cancellation requests transfer none.
pub(crate) enum UserData {
    Completion(Rc<Completion>),
    TimeoutOrCancel,
    IncomingMessage,
    EventFd,
    OutgoingMessage,
}

impl UserData {
    pub(crate) fn encode(self) -> io_uring_user_data {
        match self {
            Self::Completion(completion) => {
                io_uring_user_data::from_ptr(Rc::into_raw(completion).cast_mut().cast())
            }
            Self::TimeoutOrCancel => io_uring_user_data::zeroed(),
            Self::IncomingMessage => io_uring_user_data::from_u64(INCOMING_MESSAGE),
            Self::EventFd => io_uring_user_data::from_u64(EVENT_FD),
            Self::OutgoingMessage => io_uring_user_data::from_u64(OUTGOING_MESSAGE),
        }
    }

    /// Inspect a sender CQE without taking ownership of unrelated I/O.
    pub(crate) fn is_outgoing_message(data: io_uring_user_data) -> bool {
        data.u64_() == OUTGOING_MESSAGE
    }

    /// # Safety
    /// Every non-null, aligned pointer must come from `encode` and be
    /// decoded exactly once. Alignment alone cannot establish Rc ownership.
    pub(crate) unsafe fn decode(data: io_uring_user_data) -> Self {
        match data.u64_() {
            0 => Self::TimeoutOrCancel,
            INCOMING_MESSAGE => Self::IncomingMessage,
            EVENT_FD => Self::EventFd,
            OUTGOING_MESSAGE => Self::OutgoingMessage,
            bits if bits.is_multiple_of(align_of::<Completion>() as u64) => {
                let ptr = data.ptr().cast::<Completion>();
                assert!(!ptr.is_null(), "invalid CQE user_data");
                // SAFETY: The caller guarantees this is the one CQE for the
                // reference transferred by encode. Read the original pointer
                // field rather than reconstructing it from the integer bits.
                Self::Completion(unsafe { Rc::from_raw(ptr) })
            }
            _ => panic!("invalid CQE user_data"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[should_panic(expected = "invalid CQE user_data")]
    fn unknown_wake_token_is_not_a_completion() {
        // SAFETY: An odd token cannot be an aligned Completion pointer.
        unsafe { UserData::decode(io_uring_user_data::from_u64(7)) };
    }
}
