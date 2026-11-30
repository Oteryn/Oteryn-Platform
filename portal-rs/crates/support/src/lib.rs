//! Support tickets, appeals and sanctions executed in game (design T33, T34).

pub mod appeals;
mod attachments;
pub mod enforcement_overdue;
mod form_draft;
pub mod sanctions;
pub mod tickets;

pub mod reports;

/// Shared portal navigation registration.
pub mod navigation;

mod browser_error;

#[cfg(test)]
#[path = "../../admin/src/test_staff.rs"]
pub mod test_staff;
