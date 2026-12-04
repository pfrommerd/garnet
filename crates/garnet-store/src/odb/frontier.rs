//! Bottom-up construction: one unfinished group per level. The caller feeds
//! resolved input to the active hashers and publishes completed children before
//! passing their links up. Blob and directory writers use different cut rules.
pub(super) struct Group<T, H, S = ()> {
    pub children: Vec<T>,
    pub hash: H,
    pub state: S,
}
impl<T, H, S: Default> Group<T, H, S> {
    pub fn new(hash: H) -> Self {
        Self {
            children: vec![],
            hash,
            state: S::default(),
        }
    }
}

pub(super) struct Frontier<T, H, S = ()> {
    pub levels: Vec<Group<T, H, S>>,
}
impl<T, H: Clone, S: Default> Frontier<T, H, S> {
    pub fn new(hash: H) -> Self {
        Self {
            levels: vec![Group::new(hash)],
        }
    }
    /// If this child ends its group, return the complete group and arrange
    /// for its parent to receive the same resolved input, without rereading it.
    pub fn offer(
        &mut self,
        level: usize,
        child: T,
        cut: impl FnOnce(&[T], &mut S) -> bool,
        fresh: impl FnOnce() -> H,
    ) -> Option<Group<T, H, S>> {
        let group = &mut self.levels[level];
        group.children.push(child);
        if !cut(&group.children, &mut group.state) {
            return None;
        }
        let finished = std::mem::replace(group, Group::new(fresh()));
        if level + 1 == self.levels.len() {
            self.levels.push(Group::new(finished.hash.clone()));
        }
        Some(finished)
    }
    pub async fn finish<E, F: Future<Output = Result<T, E>>>(
        self,
        mut carry: Option<T>,
        mut publish: impl FnMut(Group<T, H, S>) -> F,
    ) -> Result<Option<T>, E> {
        for mut group in self.levels {
            if let Some(child) = carry.take() {
                group.children.push(child);
            }
            if !group.children.is_empty() {
                carry = Some(publish(group).await?);
            }
        }
        Ok(carry)
    }
}
