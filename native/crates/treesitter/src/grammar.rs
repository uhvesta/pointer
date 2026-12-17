//! A language as the highlighter runs it: the tree-sitter language with its highlights query, whose capture names
//! are the scopes tokens get, and the base scope of its text.

use std::sync::Arc;

use tree_sitter::{Language, Node, Query, QueryCursor, StreamingIterator, TextProvider, Tree};

use crate::engine::Error;
use crate::text::TextSource;
use crate::tokens::{QueryCapture, TextRange, base_scope, bracket_indices};

pub struct GrammarOptions<'a> {
    pub language_id: &'a str,
    /// The app's id for the language in token metadata (`ILanguageIdCodec.encodeLanguageId`).
    pub encoded_language_id: u32,
    pub language: Language,
    pub highlights: &'a str,
}

pub struct Grammar {
    language_id: String,
    encoded_language_id: u32,
    base_scope: Arc<str>,
    language: Language,
    highlights: Query,
    /// The scope each capture gives a token, by capture index: its name, as VS Code's queries write scopes.
    capture_scopes: Vec<Arc<str>>,
}

impl Grammar {
    pub fn new(options: GrammarOptions) -> Result<Self, Error> {
        let highlights = Query::new(&options.language, options.highlights)?;
        let capture_scopes = highlights
            .capture_names()
            .iter()
            .map(|&name| Arc::from(name))
            .collect();
        Ok(Grammar {
            language_id: options.language_id.to_owned(),
            encoded_language_id: options.encoded_language_id,
            base_scope: Arc::from(base_scope(options.language_id)),
            language: options.language,
            highlights,
            capture_scopes,
        })
    }

    pub fn language_id(&self) -> &str {
        &self.language_id
    }

    pub fn encoded_language_id(&self) -> u32 {
        self.encoded_language_id
    }

    pub fn base_scope(&self) -> &Arc<str> {
        &self.base_scope
    }

    pub fn language(&self) -> &Language {
        &self.language
    }

    /// `captureAtRange`: the highlight captures of the tree that overlap the range, in query order.
    pub fn captures(&self, tree: &Tree, text: &dyn TextSource, range: TextRange) -> Vec<QueryCapture> {
        let mut cursor = QueryCursor::new();
        cursor.set_point_range(range.start..range.end);
        self.collect_captures(&mut cursor, tree.root_node(), text)
    }

    /// The highlight captures between two byte offsets.
    pub fn captures_in_bytes(
        &self,
        tree: &Tree,
        text: &dyn TextSource,
        start_offset: usize,
        end_offset: usize,
    ) -> Vec<QueryCapture> {
        let mut cursor = QueryCursor::new();
        cursor.set_byte_range(start_offset..end_offset);
        self.collect_captures(&mut cursor, tree.root_node(), text)
    }

    fn collect_captures(
        &self,
        cursor: &mut QueryCursor,
        root: Node,
        text: &dyn TextSource,
    ) -> Vec<QueryCapture> {
        let mut result = Vec::new();
        let mut captures = cursor.captures(&self.highlights, root, NodeText(text));
        while let Some((query_match, capture_index)) = captures.next() {
            let capture = query_match.captures()[*capture_index];
            let name = &self.capture_scopes[capture.index as usize];
            let node = capture.node;
            // Skips the copy of the node's text for every capture that cannot hold a bracket.
            let brackets = if name.contains("punctuation") {
                bracket_indices(name, text.text_in_range(node.start_byte(), node.end_byte()).as_bytes())
            } else {
                Vec::new()
            };
            result.push(QueryCapture {
                name: name.clone(),
                start_index: node.start_byte(),
                end_index: node.end_byte(),
                start_position: node.start_position(),
                end_position: node.end_position(),
                bracket_indices: brackets,
                encoded_language_id: self.encoded_language_id,
            });
        }
        result
    }
}

/// The text of a node in chunks, for the query cursor's text predicates.
pub(crate) struct NodeText<'a>(pub &'a dyn TextSource);

impl<'a> TextProvider<&'a [u8]> for NodeText<'a> {
    type I = NodeChunks<'a>;

    fn text(&mut self, node: Node) -> NodeChunks<'a> {
        NodeChunks {
            text: self.0,
            offset: node.start_byte(),
            end: node.end_byte(),
        }
    }
}

pub(crate) struct NodeChunks<'a> {
    pub(crate) text: &'a dyn TextSource,
    pub(crate) offset: usize,
    pub(crate) end: usize,
}

impl<'a> Iterator for NodeChunks<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<&'a [u8]> {
        if self.offset >= self.end {
            return None;
        }
        let chunk = self.text.chunk_at(self.offset);
        if chunk.is_empty() {
            return None;
        }
        let chunk = &chunk[..chunk.len().min(self.end - self.offset)];
        self.offset += chunk.len();
        Some(chunk)
    }
}
