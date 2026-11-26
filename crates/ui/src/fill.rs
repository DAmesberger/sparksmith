//! Filled outlines: the one triangulation the app fills a concave or
//! holed outline with, exactly (Layout's copper, a plugin's drawing).
//! Moved here from Layout's copper painter so both share it.

/// Triangles covering the even-odd inside of closed `rings`: a constrained
/// Delaunay triangulation of every ring edge, each face inside when an
/// odd number of constraint edges separates it from the outer face.
/// Points the triangulation cannot take (non-finite or huge) are skipped,
/// and a crossing edge is left out rather than panic.
pub fn triangulate(rings: &[Vec<[f64; 2]>]) -> (Vec<[f64; 2]>, Vec<[u32; 3]>) {
    use spade::{ConstrainedDelaunayTriangulation, Point2, Triangulation};
    let mut cdt = ConstrainedDelaunayTriangulation::<Point2<f64>>::new();
    for ring in rings {
        let handles: Vec<_> =
            ring.iter().filter(|p| p[0].is_finite() && p[1].is_finite()).filter_map(|p| cdt.insert(Point2::new(p[0], p[1])).ok()).collect();
        let n = handles.len();
        for k in 0..n {
            let (a, b) = (handles[k], handles[(k + 1) % n]);
            if a != b && cdt.can_add_constraint(a, b) {
                cdt.add_constraint(a, b);
            }
        }
    }
    let mut inside: Vec<Option<bool>> = vec![None; cdt.num_all_faces()];
    let mut queue = std::collections::VecDeque::new();
    for face in cdt.inner_faces() {
        for edge in face.adjacent_edges() {
            if edge.rev().face().is_outer() {
                let index = face.fix().index();
                if let Some(slot) = inside.get_mut(index)
                    && slot.is_none()
                {
                    *slot = Some(edge.is_constraint_edge());
                    queue.push_back(face.fix());
                }
            }
        }
    }
    while let Some(fixed) = queue.pop_front() {
        let face = cdt.face(fixed);
        let here = inside.get(fixed.index()).copied().flatten().unwrap_or(false);
        for edge in face.adjacent_edges() {
            let Some(next) = edge.rev().face().as_inner() else {
                continue;
            };
            let index = next.fix().index();
            if let Some(slot) = inside.get_mut(index)
                && slot.is_none()
            {
                *slot = Some(here != edge.is_constraint_edge());
                queue.push_back(next.fix());
            }
        }
    }
    let vertices = cdt
        .vertices()
        .map(|v| {
            let p = v.position();
            [p.x, p.y]
        })
        .collect();
    let triangles = cdt
        .inner_faces()
        .filter(|f| inside.get(f.fix().index()).copied().flatten() == Some(true))
        .map(|f| f.vertices().map(|v| u32::try_from(v.fix().index()).unwrap_or(u32::MAX)))
        .collect();
    (vertices, triangles)
}

#[cfg(test)]
mod tests {
    use super::triangulate;

    fn area(vertices: &[[f64; 2]], triangles: &[[u32; 3]]) -> f64 {
        let at = |i: u32| vertices.get(i as usize).copied().unwrap_or([0.0; 2]);
        triangles
            .iter()
            .map(|t| {
                let [a, b, c] = t.map(at);
                ((b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0])).abs() / 2.0
            })
            .sum()
    }

    /// A concave L is covered exactly: its area, in either winding, and
    /// nothing of the notch.
    #[test]
    fn an_l_shape_is_filled_exactly() {
        let l = vec![[0.0, 0.0], [4.0, 0.0], [4.0, 1.0], [1.0, 1.0], [1.0, 3.0], [0.0, 3.0]];
        for ring in [l.clone(), l.into_iter().rev().collect()] {
            let (vertices, triangles) = triangulate(&[ring]);
            assert!((area(&vertices, &triangles) - 6.0).abs() < 1e-9);
        }
    }
}
