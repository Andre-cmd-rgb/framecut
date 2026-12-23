//! A clip's list of operations, shared by the copies of the clip.
//!
//! An edit copies the clips of the tracks it changes, and a graded film has a grade on every
//! clip: sharing the lists makes those copies cheap in time and memory. A list is copied when
//! an edit changes it, never before.

use std::ops::Deref;
use std::sync::Arc;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::model::Operation;

/// The operations of a clip in order, read like a slice. Copying it copies no operation.
#[derive(Debug, Clone, Default)]
pub struct Operations(
    /// `None` when there are none, so a plain clip holds no memory for them.
    Option<Arc<Vec<Operation>>>,
);

impl Operations {
    /// Changes the list with `f`, which gets a copy of its own if other clips share it.
    pub(crate) fn edit(&mut self, f: impl FnOnce(&mut Vec<Operation>)) {
        let mut list = match self.0.take() {
            Some(shared) => Arc::unwrap_or_clone(shared),
            None => Vec::new(),
        };
        f(&mut list);
        *self = list.into();
    }
}

impl Deref for Operations {
    type Target = [Operation];

    fn deref(&self) -> &[Operation] {
        self.0.as_deref().map_or(&[], Vec::as_slice)
    }
}

impl From<Vec<Operation>> for Operations {
    fn from(list: Vec<Operation>) -> Self {
        Operations((!list.is_empty()).then(|| Arc::new(list)))
    }
}

impl PartialEq for Operations {
    fn eq(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b) || a == b,
            (None, None) => true,
            // An empty list is always `None`.
            _ => false,
        }
    }
}

impl Eq for Operations {}

impl PartialEq<Vec<Operation>> for Operations {
    fn eq(&self, other: &Vec<Operation>) -> bool {
        **self == **other
    }
}

impl PartialEq<Operations> for Vec<Operation> {
    fn eq(&self, other: &Operations) -> bool {
        **self == **other
    }
}

impl<const N: usize> PartialEq<[Operation; N]> for Operations {
    fn eq(&self, other: &[Operation; N]) -> bool {
        **self == *other
    }
}

impl<'a> IntoIterator for &'a Operations {
    type Item = &'a Operation;
    type IntoIter = std::slice::Iter<'a, Operation>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl Serialize for Operations {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        (**self).serialize(s)
    }
}

impl<'de> Deserialize<'de> for Operations {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Vec::deserialize(d).map(Operations::from)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    fn op(id: u64) -> Operation {
        Operation::new(id, "color.grade", 1, json!({ "exposure": id }))
    }

    #[test]
    fn copies_share_the_list_until_one_changes() {
        let a = Operations::from(vec![op(1), op(2)]);
        let mut b = a.clone();
        assert!(std::ptr::eq(a.as_ptr(), b.as_ptr()));
        assert_eq!(a, b);
        b.edit(|list| {
            list.remove(0);
        });
        assert_eq!(a, [op(1), op(2)], "the other copy keeps its own");
        assert_eq!(b, vec![op(2)]);
        assert_ne!(a, b);
        // Equal lists are equal wherever they came from.
        assert_eq!(a, Operations::from(vec![op(1), op(2)]));
    }

    #[test]
    fn an_empty_list_is_nothing() {
        let mut a = Operations::from(vec![op(1)]);
        a.edit(Vec::clear);
        assert_eq!(a, Operations::default());
        assert!(a.is_empty() && a.0.is_none());
        assert_eq!(a, Operations::from(Vec::new()));
        a.edit(|list| list.push(op(7)));
        assert_eq!(a, [op(7)]);
    }

    #[test]
    fn it_is_saved_as_a_plain_list() {
        let a = Operations::from(vec![op(1)]);
        let json = serde_json::to_value(&a).unwrap();
        assert_eq!(json, serde_json::to_value([op(1)]).unwrap());
        assert_eq!(serde_json::from_value::<Operations>(json).unwrap(), a);
        assert_eq!(
            serde_json::from_value::<Operations>(Value::Array(Vec::new())).unwrap(),
            Operations::default()
        );
    }
}
