use std::sync::Arc;
use std::time::Instant;

use crate::types::{
    BackgroundGradient, BackgroundPatch, DialogueBlock, MaskMode, Rect, TextBlockStyle,
};
use crate::vn_layout::BlockRole;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct Epoch(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct SlotId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct ContentRev(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct GroupId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Fence {
    pub epoch: Epoch,
    pub slot_id: SlotId,
    pub content_rev: ContentRev,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceIdentity {
    pub raw_text: String,
    pub normalized_text: String,
    pub rect: Rect,
    pub role: BlockRole,
    pub patch_sig: Option<Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PresentationStyle {
    pub bg_patch: Option<Arc<BackgroundPatch>>,
    pub bg_rgba: Option<[u8; 4]>,
    pub bg_gradient: Option<BackgroundGradient>,
    pub text_style: Option<TextBlockStyle>,
    pub mask_mode: MaskMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlacedSlotGeometry {
    pub pos_x: i32,
    pub pos_y: i32,
    pub font_size: i32,
    pub max_width: i32,
    pub est_height: i32,
}

#[derive(Debug, Clone)]
pub struct Displayed {
    pub source: Arc<SourceIdentity>,
    pub translation: String,
    pub style: PresentationStyle,
    pub placed: PlacedSlotGeometry,
    pub rev: ContentRev,
}

#[derive(Debug, Clone)]
pub struct PendingTranslation {
    pub fence: Fence,
    pub source: Arc<SourceIdentity>,
    pub style: PresentationStyle,
    pub requested_at: Instant,
}

#[derive(Debug, Clone)]
pub enum SlotContent {
    Empty {
        pending: Option<PendingTranslation>,
    },
    Stable(Displayed),
    Replacing {
        displayed: Displayed,
        incoming: PendingTranslation,
    },
    Failed {
        source: Arc<SourceIdentity>,
        retry_at: Instant,
    },
}

impl SlotContent {
    pub fn displayed(&self) -> Option<&Displayed> {
        match self {
            Self::Stable(displayed) => Some(displayed),
            Self::Replacing { displayed, .. } => Some(displayed),
            Self::Empty { .. } | Self::Failed { .. } => None,
        }
    }

    pub fn pending(&self) -> Option<&PendingTranslation> {
        match self {
            Self::Empty { pending } => pending.as_ref(),
            Self::Replacing { incoming, .. } => Some(incoming),
            Self::Stable(_) | Self::Failed { .. } => None,
        }
    }

    pub fn begin_replace(&mut self, incoming: PendingTranslation) -> Option<Fence> {
        let (superseded, next) = match std::mem::replace(
            self,
            Self::Empty { pending: None },
        ) {
            Self::Stable(displayed) => (None, Self::Replacing { displayed, incoming }),
            Self::Replacing {
                displayed,
                incoming: old_pending,
            } => (
                Some(old_pending.fence),
                Self::Replacing {
                    displayed,
                    incoming,
                },
            ),
            Self::Empty {
                pending: old_pending,
            } => (
                old_pending.map(|p| p.fence),
                Self::Empty {
                    pending: Some(incoming),
                },
            ),
            Self::Failed { .. } => (
                None,
                Self::Empty {
                    pending: Some(incoming),
                },
            ),
        };
        *self = next;
        superseded
    }

    pub fn finish_replace(
        &mut self,
        fence: Fence,
        translation: String,
        placed: PlacedSlotGeometry,
    ) -> bool {
        let next = match self {
            Self::Replacing { displayed, incoming } if incoming.fence == fence => {
                let updated = Displayed {
                    source: Arc::clone(&incoming.source),
                    translation,
                    style: incoming.style.clone(),
                    placed,
                    rev: incoming.fence.content_rev,
                };
                let _ = displayed;
                Self::Stable(updated)
            }
            Self::Empty {
                pending: Some(pending),
            } if pending.fence == fence => Self::Stable(Displayed {
                source: Arc::clone(&pending.source),
                translation,
                style: pending.style.clone(),
                placed,
                rev: pending.fence.content_rev,
            }),
            _ => return false,
        };
        *self = next;
        true
    }

    pub fn fail_replace(&mut self, fence: Fence, retry_at: Instant) -> bool {
        match self {
            Self::Replacing { displayed, incoming } if incoming.fence == fence => {
                let stable = Self::Stable(displayed.clone());
                *self = stable;
                true
            }
            Self::Empty {
                pending: Some(pending),
            } if pending.fence == fence => {
                let source = Arc::clone(&pending.source);
                *self = Self::Failed { source, retry_at };
                true
            }
            _ => false,
        }
    }

    pub fn cancel_replace(&mut self, fence: Fence) -> bool {
        match self {
            Self::Replacing { displayed, incoming } if incoming.fence == fence => {
                *self = Self::Stable(displayed.clone());
                true
            }
            Self::Empty {
                pending: Some(pending),
            } if pending.fence == fence => {
                *self = Self::Empty { pending: None };
                true
            }
            _ => false,
        }
    }

    pub fn drop_pending(&mut self, fence: Fence) -> bool {
        match self {
            Self::Replacing { displayed, incoming } if incoming.fence == fence => {
                *self = Self::Stable(displayed.clone());
                true
            }
            Self::Empty {
                pending: Some(pending),
            } if pending.fence == fence => {
                *self = Self::Empty { pending: None };
                true
            }
            _ => false,
        }
    }

    pub fn update_style(&mut self, style: PresentationStyle) -> bool {
        match self {
            Self::Stable(displayed) => {
                if displayed.style == style {
                    false
                } else {
                    displayed.style = style;
                    true
                }
            }
            Self::Replacing { displayed, incoming } => {
                let mut changed = false;
                if displayed.style != style {
                    displayed.style = style.clone();
                    changed = true;
                }
                if incoming.style != style {
                    incoming.style = style;
                    changed = true;
                }
                changed
            }
            Self::Empty {
                pending: Some(pending),
            } => {
                if pending.style == style {
                    false
                } else {
                    pending.style = style;
                    true
                }
            }
            Self::Empty { pending: None } | Self::Failed { .. } => false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct SceneSlot {
    pub id: SlotId,
    pub group_id: Option<GroupId>,
    pub role: BlockRole,
    pub rect: Rect,
    pub content: SlotContent,
    pub absent_streak: u32,
    pub last_seen_at: Instant,
}

#[derive(Debug, Clone)]
pub struct ObservedBlock {
    pub block: DialogueBlock,
    pub role: BlockRole,
    pub style: PresentationStyle,
    pub speaker: Option<String>,
}
