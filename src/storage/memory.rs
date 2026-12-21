//! `Memory` engine: every INSERT appends one in-memory block.

use crate::block::Block;
use crate::storage::{PartSummary, ScanChunk, ScanStats, ScanTask};

#[derive(Clone, Debug, Default)]
pub struct MemoryStore {
    pub blocks: Vec<Block>,
}

impl MemoryStore {
    pub fn new() -> MemoryStore {
        MemoryStore { blocks: Vec::new() }
    }

    pub fn insert(&mut self, block: Block) {
        if block.num_rows > 0 {
            self.blocks.push(block);
        }
    }

    pub fn total_rows(&self) -> usize {
        self.blocks.iter().map(|b| b.num_rows).sum()
    }

    pub fn plan_scan(&self, columns: Vec<usize>) -> ScanTask {
        let mut chunks = Vec::new();
        let mut read_rows = 0u64;
        for (i, block) in self.blocks.iter().enumerate() {
            if block.num_rows == 0 {
                continue;
            }
            chunks.push(ScanChunk {
                source: i,
                row_start: 0,
                row_end: block.num_rows,
            });
            read_rows += block.num_rows as u64;
        }
        let blocks = self.blocks.len();
        let stats = ScanStats {
            read_rows,
            total_rows: read_rows,
            selected_parts: blocks,
            total_parts: blocks,
            selected_granules: blocks,
            total_granules: blocks,
        };
        ScanTask {
            columns,
            chunks,
            stats,
        }
    }

    pub fn part_summaries(&self) -> Vec<PartSummary> {
        self.blocks
            .iter()
            .enumerate()
            .map(|(i, b)| PartSummary {
                name: format!("block_{}", i + 1),
                rows: b.num_rows,
                granules: 1,
            })
            .collect()
    }
}
