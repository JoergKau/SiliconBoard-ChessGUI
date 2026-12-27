//! The moves of a game as a tree: the game itself, its variations, comments
//! and move marks.
//!
//! The first child of a move is the one that continues the line; the others
//! are variations. The first child of the start, its first child and so on is
//! therefore the game as it was played: the *main line*.
//!
//! [`GameState`](super::GameState) owns a tree and adds the starting position
//! and the cursor. Moves are checked there, so the tree trusts what it gets.

use shakmaty::{Chess, Color, Position};

use super::game_state::Ply;

/// A move in a [`GameTree`]. An id stays valid as long as the tree exists, and
/// is not used again after the move was deleted.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct NodeId(usize);

/// One move with everything that belongs to it.
#[derive(Clone, Debug)]
pub struct Node {
    /// The move and the position after it.
    pub ply: Ply,
    /// The move before it, or `None` when it starts from the first position.
    pub parent: Option<NodeId>,
    /// Numeric annotation glyphs (`$1` = `!`), in the order they were given.
    pub nags: Vec<u8>,
    /// Comments in front of the move. Only the first move of a variation has
    /// them; elsewhere such a comment belongs to the move before.
    pub before: Vec<String>,
    /// Comments after the move.
    pub comments: Vec<String>,
    /// The replies. The first one continues the line.
    children: Vec<NodeId>,
}

/// All moves of a game. See the module documentation.
#[derive(Clone, Debug, Default)]
pub struct GameTree {
    nodes: Vec<Node>,
    /// The first moves: that of the game, then variations.
    roots: Vec<NodeId>,
    /// Comments before the first move.
    intro: Vec<String>,
}

/// A piece of the game text, in the order PGN writes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TreeItem {
    /// A move, with its number where one is needed (`12.` or `12...`).
    Move {
        /// The move.
        node: NodeId,
        /// The move number in front of it.
        number: Option<String>,
        /// Variations around it; 0 is the main line.
        depth: usize,
    },
    /// A comment.
    Comment {
        /// Its text.
        text: String,
        /// The move it belongs to, `None` before the first move.
        node: Option<NodeId>,
        /// Variations around it.
        depth: usize,
    },
    /// A variation begins. `depth` counts it already.
    Open {
        /// Variations around what follows.
        depth: usize,
    },
    /// A variation ends.
    Close {
        /// Variations around what came before.
        depth: usize,
    },
}

impl GameTree {
    /// The data of a move.
    pub fn node(&self, id: NodeId) -> &Node {
        &self.nodes[id.0]
    }

    /// The data of a move, to change it.
    pub fn node_mut(&mut self, id: NodeId) -> &mut Node {
        &mut self.nodes[id.0]
    }

    /// The replies to a move, or the first moves for `None`.
    pub fn children(&self, parent: Option<NodeId>) -> &[NodeId] {
        match parent {
            Some(id) => &self.nodes[id.0].children,
            None => &self.roots,
        }
    }

    /// [`Self::children`], to change their order.
    fn children_mut(&mut self, parent: Option<NodeId>) -> &mut Vec<NodeId> {
        match parent {
            Some(id) => &mut self.nodes[id.0].children,
            None => &mut self.roots,
        }
    }

    /// Add a reply to `parent`. It continues the line when it is the first
    /// one, and starts a variation otherwise.
    pub fn add(&mut self, parent: Option<NodeId>, ply: Ply) -> NodeId {
        let id = NodeId(self.nodes.len());
        self.nodes.push(Node {
            ply,
            parent,
            nags: Vec::new(),
            before: Vec::new(),
            comments: Vec::new(),
            children: Vec::new(),
        });
        self.children_mut(parent).push(id);
        id
    }

    /// Delete a move and all that follows it.
    pub fn remove(&mut self, id: NodeId) {
        let parent = self.node(id).parent;
        self.children_mut(parent).retain(|child| *child != id);
    }

    /// Whether a move is still in the tree.
    pub fn contains(&self, id: NodeId) -> bool {
        let mut id = id;
        loop {
            if id.0 >= self.nodes.len() {
                return false;
            }
            let parent = self.node(id).parent;
            if !self.children(parent).contains(&id) {
                return false;
            }
            match parent {
                Some(parent) => id = parent,
                None => return true,
            }
        }
    }

    /// The moves from the start to `id`, both included.
    pub fn path(&self, id: Option<NodeId>) -> Vec<NodeId> {
        let mut path = Vec::new();
        let mut at = id;
        while let Some(id) = at {
            path.push(id);
            at = self.node(id).parent;
        }
        path.reverse();
        path
    }

    /// The move that continues the line after `id`.
    pub fn next(&self, id: Option<NodeId>) -> Option<NodeId> {
        self.children(id).first().copied()
    }

    /// The moves of the game itself, without variations.
    pub fn main_line(&self) -> Vec<NodeId> {
        std::iter::successors(self.next(None), |id| self.next(Some(*id))).collect()
    }

    /// Whether `id` is the first of its siblings.
    fn continues_line(&self, id: NodeId) -> bool {
        self.children(self.node(id).parent).first() == Some(&id)
    }

    /// Whether `id` belongs to the game itself.
    pub fn is_main(&self, id: NodeId) -> bool {
        self.variation_start(id).is_none()
    }

    /// The first move of the innermost variation `id` is in.
    pub fn variation_start(&self, id: NodeId) -> Option<NodeId> {
        std::iter::successors(Some(id), |id| self.node(*id).parent)
            .find(|id| !self.continues_line(*id))
    }

    /// Move the innermost variation around `id` one place up. The first
    /// variation changes places with the line it leaves. `false` on the main
    /// line.
    pub fn promote(&mut self, id: NodeId) -> bool {
        let Some(start) = self.variation_start(id) else {
            return false;
        };
        let parent = self.node(start).parent;
        let siblings = self.children_mut(parent);
        if let Some(at) = siblings.iter().position(|sibling| *sibling == start) {
            siblings.swap(at, at - 1);
        }
        self.tidy_comments(parent);
        true
    }

    /// Make the line through `id` the main line.
    pub fn make_main(&mut self, id: NodeId) -> bool {
        let mut changed = false;
        while self.promote(id) {
            changed = true;
        }
        changed
    }

    /// A move that now continues its line cannot have a comment in front of
    /// it: PGN would read that as a comment on the move before.
    fn tidy_comments(&mut self, parent: Option<NodeId>) {
        let Some(first) = self.next(parent) else {
            return;
        };
        let before = std::mem::take(&mut self.node_mut(first).before);
        self.node_mut(first).comments.splice(0..0, before);
    }

    /// The comments before the first move.
    pub fn intro(&self) -> &[String] {
        &self.intro
    }

    /// The comments after `id`, or before the first move for `None`.
    pub fn comments(&self, id: Option<NodeId>) -> &[String] {
        match id {
            Some(id) => &self.node(id).comments,
            None => &self.intro,
        }
    }

    /// [`Self::comments`], to change them.
    pub fn comments_mut(&mut self, id: Option<NodeId>) -> &mut Vec<String> {
        match id {
            Some(id) => &mut self.node_mut(id).comments,
            None => &mut self.intro,
        }
    }

    /// The whole game in the order PGN writes it.
    pub fn items(&self, start: &Chess) -> Vec<TreeItem> {
        /// What is still to be written.
        enum Step {
            /// A line from this move on; the flag asks for a number in front
            /// of a black move too.
            Line(NodeId, bool, usize),
            Open(usize),
            Close(usize),
        }
        let mut items = Vec::with_capacity(self.nodes.len() + 8);
        let comment = |text: &String, node, depth| TreeItem::Comment {
            text: text.clone(),
            node,
            depth,
        };
        items.extend(self.intro.iter().map(|text| comment(text, None, 0)));
        let mut steps: Vec<Step> = self
            .next(None)
            .map(|first| Step::Line(first, true, 0))
            .into_iter()
            .collect();
        while let Some(step) = steps.pop() {
            let (id, numbered, depth) = match step {
                Step::Line(id, numbered, depth) => (id, numbered, depth),
                Step::Open(depth) => {
                    items.push(TreeItem::Open { depth });
                    continue;
                }
                Step::Close(depth) => {
                    items.push(TreeItem::Close { depth });
                    continue;
                }
            };
            let node = self.node(id);
            let position = node
                .parent
                .map_or(start, |parent| &self.node(parent).ply.after);
            let number = position.fullmoves();
            items.extend(
                node.before
                    .iter()
                    .map(|text| comment(text, Some(id), depth)),
            );
            items.push(TreeItem::Move {
                node: id,
                number: match position.turn() {
                    Color::White => Some(format!("{number}.")),
                    Color::Black if numbered => Some(format!("{number}...")),
                    Color::Black => None,
                },
                depth,
            });
            items.extend(
                node.comments
                    .iter()
                    .map(|text| comment(text, Some(id), depth)),
            );
            let variations: &[NodeId] = match self.children(node.parent) {
                [first, others @ ..] if *first == id => others,
                _ => &[],
            };
            // The steps are taken from the end of the list.
            if let Some(next) = node.children.first() {
                let interrupted = !node.comments.is_empty() || !variations.is_empty();
                steps.push(Step::Line(*next, interrupted, depth));
            }
            for variation in variations.iter().rev() {
                steps.push(Step::Close(depth + 1));
                steps.push(Step::Line(*variation, true, depth + 1));
                steps.push(Step::Open(depth + 1));
            }
        }
        items
    }
}
