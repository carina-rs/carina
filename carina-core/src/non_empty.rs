//! A vector that is statically guaranteed to contain at least one
//! element. Encoding the invariant in the type lets readers skip
//! defensive `is_empty` checks and forces empty handling at the
//! conversion boundary instead of at every read site.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NonEmptyVec<T> {
    // Invariant: never empty. Maintained by every constructor.
    inner: Vec<T>,
}

impl<T: crate::resource::DifferEq> crate::resource::DifferEq for NonEmptyVec<T> {
    fn differ_eq(&self, other: &Self) -> bool {
        let Self { inner: left_inner } = self;
        let Self { inner: right_inner } = other;
        crate::resource::DifferEq::differ_eq(left_inner, right_inner)
    }
}

impl<T> NonEmptyVec<T> {
    pub fn from_vec(v: Vec<T>) -> Option<Self> {
        if v.is_empty() {
            None
        } else {
            Some(Self { inner: v })
        }
    }

    pub fn push(&mut self, item: T) {
        self.inner.push(item);
    }

    pub fn into_vec(self) -> Vec<T> {
        self.inner
    }

    pub fn iter(&self) -> std::slice::Iter<'_, T> {
        self.inner.iter()
    }

    pub(crate) fn as_mut_slice(&mut self) -> &mut [T] {
        &mut self.inner
    }

    pub fn as_slice(&self) -> &[T] {
        &self.inner
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_vec_empty_returns_none() {
        assert!(NonEmptyVec::<i32>::from_vec(Vec::new()).is_none());
    }

    #[test]
    fn from_vec_preserves_order() {
        let nev = NonEmptyVec::from_vec(vec![1, 2, 3]).unwrap();
        let collected: Vec<_> = nev.iter().copied().collect();
        assert_eq!(collected, vec![1, 2, 3]);
        assert_eq!(nev.as_slice(), &[1, 2, 3]);
    }

    #[test]
    fn push_preserves_non_empty_and_into_vec_returns_inner() {
        let mut nev = NonEmptyVec::from_vec(vec![1]).unwrap();
        nev.push(2);
        assert_eq!(nev.into_vec(), vec![1, 2]);
    }
}
