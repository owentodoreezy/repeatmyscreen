//! Коды Хаффмана AAC: двоичное дерево из пар (код, длина).

use super::bits::BitReader;
use super::EldError;

pub struct Huffman {
    /// Узел: [потомок для 0, потомок для 1]. Отрицательное значение – лист: !символ.
    nodes: Vec<[i32; 2]>,
}

const EMPTY: i32 = 0;

impl Huffman {
    pub fn new<C: Copy + Into<u32>>(codes: &[C], bits: &[u8]) -> Self {
        let mut nodes = vec![[EMPTY; 2]];
        for (sym, (&code, &len)) in codes.iter().zip(bits).enumerate() {
            let code: u32 = code.into();
            let mut node = 0usize;
            for i in (0..u32::from(len)).rev() {
                let b = ((code >> i) & 1) as usize;
                if i == 0 {
                    assert_eq!(nodes[node][b], EMPTY, "коды пересекаются");
                    nodes[node][b] = !(sym as i32);
                } else {
                    if nodes[node][b] == EMPTY {
                        nodes.push([EMPTY; 2]);
                        nodes[node][b] = (nodes.len() - 1) as i32;
                    }
                    assert!(nodes[node][b] > 0, "код – начало другого");
                    node = nodes[node][b] as usize;
                }
            }
        }
        Self { nodes }
    }

    pub fn decode(&self, r: &mut BitReader) -> Result<usize, EldError> {
        let mut node = 0usize;
        loop {
            let next = self.nodes[node][r.bit()? as usize];
            if next < 0 {
                return Ok(!next as usize);
            }
            if next == EMPTY {
                return Err(EldError::BadCode);
            }
            node = next as usize;
        }
    }
}
