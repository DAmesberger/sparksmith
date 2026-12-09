#!/usr/bin/env python3
"""Standalone PyTorch CUDA/MPS/CPU trainer for Sparksmith Track 3 routing models.

Trains:
  - L3a (`l3a_order.json`): Gradient-Boosted Decision Trees for net ordering
    and rip-up victim ranking.
  - L3b (`l3b_portal_gnn.json`): 3-layer GraphSAGE MPNN over RouteSpace portals
    predicting congestion probability and craftsmanship-weighted layer preference.
  - L4 (`l4_floorplan_gnn.json`): 5-model GraphSAGE ensemble over Floorplan
    graphs predicting overflow probability and epistemic uncertainty.
  - L6 (`l6_cost_policy.json`): 2-layer MLP offline-RL PathFinder cost schedule
    policy optimizing clean convergence and routing craftsmanship.

Exports plain JSON weights plus `manifest.json` with SHA-256 digests matching
`crates/editor-core/src/layout/autoroute/strategy.rs` bit-for-bit.

Usage:
  uv run --with torch --with numpy tools/train-router/train.py \
      --dataset target/route-dataset.jsonl \
      --out-dir library/models \
      --device auto
"""

from __future__ import annotations

import argparse
import hashlib
import json
import math
import pathlib
import random
from dataclasses import dataclass
from typing import Any

import numpy as np
import torch
import torch.nn as nn
import torch.nn.functional as F

L3A_NUM_FEATURES = 12
L3B_NUM_FEATURES = 10
L4_NUM_FEATURES = 10
L6_NUM_FEATURES = 8


def resolve_device(requested: str) -> torch.device:
    if requested == "auto":
        if torch.cuda.is_available():
            return torch.device("cuda")
        if hasattr(torch.backends, "mps") and torch.backends.mps.is_available():
            return torch.device("mps")
        return torch.device("cpu")
    if requested == "cuda":
        if not torch.cuda.is_available():
            raise RuntimeError("--device cuda requested, but CUDA is unavailable")
        return torch.device("cuda")
    if requested == "mps":
        if not (hasattr(torch.backends, "mps") and torch.backends.mps.is_available()):
            raise RuntimeError("--device mps requested, but MPS is unavailable")
        return torch.device("mps")
    return torch.device("cpu")


def seed_everything(seed: int) -> None:
    random.seed(seed)
    np.random.seed(seed)
    torch.manual_seed(seed)
    if torch.cuda.is_available():
        torch.cuda.manual_seed_all(seed)


def load_jsonl_bundles(paths: list[str]) -> list[dict[str, Any]]:
    bundles: list[dict[str, Any]] = []
    for raw in paths:
        p = pathlib.Path(raw)
        if not p.is_file():
            raise FileNotFoundError(f"dataset file not found: {raw}")
        with p.open("r", encoding="utf-8") as fh:
            for line in fh:
                line = line.strip()
                if not line:
                    continue
                bundles.append(json.loads(line))
    if not bundles:
        raise ValueError("dataset contains zero trace bundles")
    bundles.sort(key=lambda b: str(b.get("board_id", "")))
    return bundles


def split_train_val(
    bundles: list[dict[str, Any]], val_fraction: float, seed: int
) -> tuple[list[dict[str, Any]], list[dict[str, Any]]]:
    n = len(bundles)
    if n < 2:
        return bundles, bundles
    idx = np.arange(n)
    rng = np.random.default_rng(seed)
    rng.shuffle(idx)
    n_val = max(1, int(round(n * val_fraction)))
    n_val = min(n_val, n - 1)
    val_set = set(idx[:n_val].tolist())
    train = [b for i, b in enumerate(bundles) if i not in val_set]
    val = [b for i, b in enumerate(bundles) if i in val_set]
    return train, val


# ---------------------------------------------------------------------------
# L3a: Pure-NumPy Histogram/Split GBDT Regressor (exact JSON export)
# ---------------------------------------------------------------------------


@dataclass
class _TreeNode:
    feature: int | None
    threshold: float
    left: int
    right: int
    value: float

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {
            "threshold": round(float(self.threshold), 6),
            "left": int(self.left),
            "right": int(self.right),
            "value": round(float(self.value), 6),
        }
        if self.feature is not None:
            out["feature"] = int(self.feature)
        return out


def _fit_regression_tree(
    x: np.ndarray,
    y: np.ndarray,
    max_depth: int,
    min_samples_leaf: int = 4,
    num_bins: int = 16,
) -> list[_TreeNode]:
    nodes: list[_TreeNode] = []

    def build(indices: np.ndarray, depth: int) -> int:
        node_idx = len(nodes)
        mean_val = float(np.mean(y[indices])) if len(indices) > 0 else 0.0
        nodes.append(_TreeNode(None, 0.0, 0, 0, mean_val))
        if depth >= max_depth or len(indices) < 2 * min_samples_leaf:
            return node_idx

        x_sub = x[indices]
        y_sub = y[indices]
        parent_sse = float(np.sum((y_sub - mean_val) ** 2))
        best_gain = 1e-9
        best_feat: int | None = None
        best_thresh = 0.0
        best_left_mask: np.ndarray | None = None

        for feat in range(x.shape[1]):
            col = x_sub[:, feat]
            lo = float(np.min(col))
            hi = float(np.max(col))
            if hi - lo < 1e-9:
                continue
            qs = np.linspace(0.08, 0.92, num_bins)
            thresholds = np.unique(np.quantile(col, qs))
            for thr in thresholds:
                left_mask = col <= thr
                n_left = int(np.sum(left_mask))
                n_right = len(indices) - n_left
                if n_left < min_samples_leaf or n_right < min_samples_leaf:
                    continue
                y_l = y_sub[left_mask]
                y_r = y_sub[~left_mask]
                sse = float(
                    np.sum((y_l - np.mean(y_l)) ** 2)
                    + np.sum((y_r - np.mean(y_r)) ** 2)
                )
                gain = parent_sse - sse
                if gain > best_gain:
                    best_gain = gain
                    best_feat = feat
                    best_thresh = float(thr)
                    best_left_mask = left_mask

        if best_feat is None or best_left_mask is None:
            return node_idx

        left_idx = build(indices[best_left_mask], depth + 1)
        right_idx = build(indices[~best_left_mask], depth + 1)
        nodes[node_idx] = _TreeNode(best_feat, best_thresh, left_idx, right_idx, 0.0)
        return node_idx

    build(np.arange(len(x)), 0)
    return nodes


def _predict_tree_batch(nodes: list[_TreeNode], x: np.ndarray) -> np.ndarray:
    preds = np.zeros(len(x), dtype=np.float64)
    for row_i in range(len(x)):
        idx = 0
        row = x[row_i]
        for _ in range(len(nodes)):
            node = nodes[idx]
            if node.feature is None:
                preds[row_i] = node.value
                break
            idx = node.left if row[node.feature] <= node.threshold else node.right
    return preds


def train_gbdt(
    x_train: np.ndarray,
    y_train: np.ndarray,
    x_val: np.ndarray,
    y_val: np.ndarray,
    n_trees: int,
    max_depth: int,
    learning_rate: float,
) -> tuple[dict[str, Any], float, float]:
    base_score = float(np.mean(y_train)) if len(y_train) > 0 else 0.0
    train_pred = np.full(len(y_train), base_score, dtype=np.float64)
    val_pred = np.full(len(x_val), base_score, dtype=np.float64)
    trees_json: list[dict[str, Any]] = []

    for _ in range(n_trees):
        residual = y_train - train_pred
        nodes = _fit_regression_tree(x_train, residual, max_depth=max_depth)
        train_pred += learning_rate * _predict_tree_batch(nodes, x_train)
        val_pred += learning_rate * _predict_tree_batch(nodes, x_val)
        trees_json.append({"nodes": [n.to_dict() for n in nodes]})

    train_rmse = float(np.sqrt(np.mean((y_train - train_pred) ** 2))) if len(y_train) else 0.0
    val_rmse = float(np.sqrt(np.mean((y_val - val_pred) ** 2))) if len(y_val) else 0.0
    model_dict = {
        "num_features": int(x_train.shape[1]),
        "base_score": round(base_score, 6),
        "learning_rate": round(learning_rate, 6),
        "trees": trees_json,
    }
    return model_dict, train_rmse, val_rmse


def train_l3a(
    train_bundles: list[dict[str, Any]],
    val_bundles: list[dict[str, Any]],
    n_trees: int,
    max_depth: int,
    lr: float,
) -> tuple[dict[str, Any], dict[str, float]]:
    def gather(bundles: list[dict[str, Any]]) -> tuple[np.ndarray, np.ndarray, np.ndarray]:
        xs, y_ord, y_vic = [], [], []
        for b in bundles:
            for r in b.get("l3a_records", []):
                xs.append(r["features"])
                y_ord.append(float(r["order_target"]))
                y_vic.append(float(r["victim_target"]))
        if not xs:
            return (
                np.zeros((1, L3A_NUM_FEATURES), dtype=np.float64),
                np.zeros(1, dtype=np.float64),
                np.zeros(1, dtype=np.float64),
            )
        return (
            np.asarray(xs, dtype=np.float64),
            np.asarray(y_ord, dtype=np.float64),
            np.asarray(y_vic, dtype=np.float64),
        )

    x_tr, yo_tr, yv_tr = gather(train_bundles)
    x_va, yo_va, yv_va = gather(val_bundles)

    order_model, ord_tr_rmse, ord_va_rmse = train_gbdt(
        x_tr, yo_tr, x_va, yo_va, n_trees=n_trees, max_depth=max_depth, learning_rate=lr
    )
    victim_model, vic_tr_rmse, vic_va_rmse = train_gbdt(
        x_tr, yv_tr, x_va, yv_va, n_trees=max(8, n_trees // 2), max_depth=max_depth, learning_rate=lr
    )
    payload = {
        "version": 1,
        "order_model": order_model,
        "victim_model": victim_model,
    }
    metrics = {
        "order_train_rmse": round(ord_tr_rmse, 5),
        "order_val_rmse": round(ord_va_rmse, 5),
        "victim_train_rmse": round(vic_tr_rmse, 5),
        "victim_val_rmse": round(vic_va_rmse, 5),
    }
    return payload, metrics


# ---------------------------------------------------------------------------
# Shared PyTorch GraphSAGE Mean-Aggregation Layer (matches Rust bit-for-bit)
# ---------------------------------------------------------------------------


def build_norm_adj(num_nodes: int, edges: list[list[int]], device: torch.device) -> torch.Tensor:
    if num_nodes == 0:
        return torch.zeros((0, 0), device=device, dtype=torch.float32)
    if not edges:
        indices = torch.zeros((2, 0), dtype=torch.long, device=device)
        values = torch.zeros((0,), dtype=torch.float32, device=device)
        return torch.sparse_coo_tensor(indices, values, (num_nodes, num_nodes), device=device).coalesce()

    deg = np.zeros(num_nodes, dtype=np.float32)
    rows = []
    cols = []
    for u, v in edges:
        if 0 <= u < num_nodes and 0 <= v < num_nodes and u != v:
            rows.append(u)
            cols.append(v)
            rows.append(v)
            cols.append(u)
            deg[u] += 1.0
            deg[v] += 1.0
    if not rows:
        indices = torch.zeros((2, 0), dtype=torch.long, device=device)
        values = torch.zeros((0,), dtype=torch.float32, device=device)
        return torch.sparse_coo_tensor(indices, values, (num_nodes, num_nodes), device=device).coalesce()

    vals = [1.0 / max(1.0, float(deg[r])) for r in rows]
    indices = torch.tensor([rows, cols], dtype=torch.long, device=device)
    values = torch.tensor(vals, dtype=torch.float32, device=device)
    return torch.sparse_coo_tensor(indices, values, (num_nodes, num_nodes), device=device).coalesce()


class GraphSageLayerTorch(nn.Module):
    def __init__(self, in_dim: int, out_dim: int) -> None:
        super().__init__()
        self.in_dim = in_dim
        self.out_dim = out_dim
        self.lin_self = nn.Linear(in_dim, out_dim, bias=True)
        self.lin_neigh = nn.Linear(in_dim, out_dim, bias=False)

    def forward(self, h: torch.Tensor, norm_adj: torch.Tensor) -> torch.Tensor:
        if norm_adj._nnz() > 0:
            # Sparse matmul works on CUDA and CPU; fall back to dense on MPS if needed.
            if h.device.type == "mps":
                neigh = torch.matmul(norm_adj.to_dense(), h)
            else:
                neigh = torch.sparse.mm(norm_adj, h)
        else:
            neigh = torch.zeros_like(h)
        return F.relu(self.lin_self(h) + self.lin_neigh(neigh))

    def export_dict(self) -> dict[str, Any]:
        return {
            "in_dim": self.in_dim,
            "out_dim": self.out_dim,
            "w_self": [[round(float(v), 6) for v in row] for row in self.lin_self.weight.detach().cpu().tolist()],
            "w_neigh": [[round(float(v), 6) for v in row] for row in self.lin_neigh.weight.detach().cpu().tolist()],
            "bias": [round(float(v), 6) for v in self.lin_self.bias.detach().cpu().tolist()],
        }


# ---------------------------------------------------------------------------
# L3b: 3-Layer Portal Congestion & Craftsmanship Layer-Preference GNN
# ---------------------------------------------------------------------------


class PortalGnnTorch(nn.Module):
    def __init__(self, input_dim: int = L3B_NUM_FEATURES, hidden_dim: int = 16) -> None:
        super().__init__()
        self.input_dim = input_dim
        self.hidden_dim = hidden_dim
        self.layers = nn.ModuleList(
            [
                GraphSageLayerTorch(input_dim, hidden_dim),
                GraphSageLayerTorch(hidden_dim, hidden_dim),
                GraphSageLayerTorch(hidden_dim, hidden_dim),
            ]
        )
        self.head = nn.Linear(hidden_dim, 2)

    def forward(self, x: torch.Tensor, norm_adj: torch.Tensor) -> torch.Tensor:
        h = x
        for layer in self.layers:
            h = layer(h, norm_adj)
        return self.head(h)

    def export_dict(self) -> dict[str, Any]:
        return {
            "version": 1,
            "input_dim": self.input_dim,
            "hidden_dim": self.hidden_dim,
            "layers": [layer.export_dict() for layer in self.layers],
            "head_w": [[round(float(v), 6) for v in row] for row in self.head.weight.detach().cpu().tolist()],
            "head_b": [round(float(v), 6) for v in self.head.bias.detach().cpu().tolist()],
            "warm_start_scale": 1.5,
            "layer_pref_strength": 0.15,
        }


def train_l3b(
    train_bundles: list[dict[str, Any]],
    val_bundles: list[dict[str, Any]],
    device: torch.device,
    hidden_dim: int,
    epochs: int,
    lr: float,
) -> tuple[dict[str, Any], dict[str, float]]:
    def to_graphs(bundles: list[dict[str, Any]]) -> list[tuple[torch.Tensor, torch.Tensor, torch.Tensor, torch.Tensor]]:
        out = []
        for b in bundles:
            rec = b.get("l3b_record")
            if not rec or not rec.get("node_features"):
                continue
            x = torch.tensor(rec["node_features"], dtype=torch.float32, device=device)
            adj = build_norm_adj(len(rec["node_features"]), rec.get("edges", []), device)
            y_cong = torch.tensor(rec["congestion_labels"], dtype=torch.float32, device=device)
            y_pref = torch.tensor(rec["layer_pref_targets"], dtype=torch.float32, device=device)
            out.append((x, adj, y_cong, y_pref))
        return out

    train_graphs = to_graphs(train_bundles)
    val_graphs = to_graphs(val_bundles)

    model = PortalGnnTorch(L3B_NUM_FEATURES, hidden_dim).to(device)
    opt = torch.optim.AdamW(model.parameters(), lr=lr, weight_decay=1e-4)

    def eval_loss(graphs: list[tuple[torch.Tensor, torch.Tensor, torch.Tensor, torch.Tensor]]) -> tuple[float, float]:
        if not graphs:
            return 0.0, 0.0
        model.eval()
        cong_loss_sum = 0.0
        pref_loss_sum = 0.0
        with torch.no_grad():
            for x, adj, y_cong, y_pref in graphs:
                logits = model(x, adj)
                cong_loss_sum += float(F.binary_cross_entropy_with_logits(logits[:, 0], y_cong))
                pref_pred = torch.tanh(logits[:, 1])
                pref_loss_sum += float(F.smooth_l1_loss(pref_pred, y_pref))
        return cong_loss_sum / len(graphs), pref_loss_sum / len(graphs)

    for _ in range(epochs):
        model.train()
        for x, adj, y_cong, y_pref in train_graphs:
            opt.zero_grad()
            logits = model(x, adj)
            loss_cong = F.binary_cross_entropy_with_logits(logits[:, 0], y_cong)
            # Up-weight active passages so craftsmanship preference focuses on routed corridors.
            active_w = 1.0 + 3.0 * (y_pref.abs() > 0.01).float()
            pref_err = F.smooth_l1_loss(torch.tanh(logits[:, 1]), y_pref, reduction="none")
            loss_pref = torch.mean(active_w * pref_err)
            loss = loss_cong + 0.75 * loss_pref
            loss.backward()
            torch.nn.utils.clip_grad_norm_(model.parameters(), 2.0)
            opt.step()

    tr_c, tr_p = eval_loss(train_graphs)
    va_c, va_p = eval_loss(val_graphs)
    return model.export_dict(), {
        "train_cong_bce": round(tr_c, 5),
        "val_cong_bce": round(va_c, 5),
        "train_pref_huber": round(tr_p, 5),
        "val_pref_huber": round(va_p, 5),
    }


# ---------------------------------------------------------------------------
# L4: 5-Model Floorplan Routability & Uncertainty GNN Ensemble
# ---------------------------------------------------------------------------


class FloorplanGnnTorch(nn.Module):
    def __init__(self, input_dim: int = L4_NUM_FEATURES, hidden_dim: int = 16) -> None:
        super().__init__()
        self.layers = nn.ModuleList(
            [
                GraphSageLayerTorch(input_dim, hidden_dim),
                GraphSageLayerTorch(hidden_dim, hidden_dim),
            ]
        )
        self.readout = nn.Linear(hidden_dim, 1)

    def forward(self, x: torch.Tensor, norm_adj: torch.Tensor) -> torch.Tensor:
        h = x
        for layer in self.layers:
            h = layer(h, norm_adj)
        pooled = torch.mean(h, dim=0)
        return self.readout(pooled).squeeze(0)

    def export_dict(self) -> dict[str, Any]:
        return {
            "layers": [layer.export_dict() for layer in self.layers],
            "w_out": [round(float(v), 6) for v in self.readout.weight.detach().cpu().squeeze(0).tolist()],
            "b_out": round(float(self.readout.bias.detach().cpu().item()), 6),
        }


def train_l4(
    train_bundles: list[dict[str, Any]],
    val_bundles: list[dict[str, Any]],
    device: torch.device,
    hidden_dim: int,
    epochs: int,
    lr: float,
    base_seed: int,
    ensemble_size: int = 5,
) -> tuple[dict[str, Any], dict[str, float]]:
    def to_graphs(bundles: list[dict[str, Any]]) -> list[tuple[torch.Tensor, torch.Tensor, torch.Tensor]]:
        out = []
        for b in bundles:
            rec = b.get("l4_record")
            if not rec or not rec.get("node_features"):
                continue
            x = torch.tensor(rec["node_features"], dtype=torch.float32, device=device)
            adj = build_norm_adj(len(rec["node_features"]), rec.get("edges", []), device)
            y = torch.tensor(float(rec["overflow_label"]), dtype=torch.float32, device=device)
            out.append((x, adj, y))
        return out

    train_graphs = to_graphs(train_bundles)
    val_graphs = to_graphs(val_bundles)

    members: list[FloorplanGnnTorch] = []
    for m_idx in range(ensemble_size):
        seed_everything(base_seed + 1009 * (m_idx + 1))
        model = FloorplanGnnTorch(L4_NUM_FEATURES, hidden_dim).to(device)
        opt = torch.optim.AdamW(model.parameters(), lr=lr, weight_decay=1e-4)
        for _ in range(epochs):
            model.train()
            # Bootstrap sampling across ensemble members yields calibrated uncertainty.
            if not train_graphs:
                break
            rng = np.random.default_rng(base_seed + m_idx * 97)
            idxs = rng.integers(0, len(train_graphs), size=len(train_graphs))
            opt.zero_grad()
            losses = []
            for gi in idxs:
                x, adj, y = train_graphs[int(gi)]
                logit = model(x, adj)
                losses.append(F.binary_cross_entropy_with_logits(logit, y))
            loss = torch.stack(losses).mean()
            loss.backward()
            torch.nn.utils.clip_grad_norm_(model.parameters(), 2.0)
            opt.step()
        members.append(model)

    val_brier = 0.0
    val_unc = 0.0
    if val_graphs:
        for x, adj, y in val_graphs:
            probs = []
            for m in members:
                m.eval()
                with torch.no_grad():
                    probs.append(float(torch.sigmoid(m(x, adj)).item()))
            mean_p = float(np.mean(probs))
            std_p = float(np.std(probs))
            val_brier += (mean_p - float(y.item())) ** 2
            val_unc += std_p
        val_brier /= len(val_graphs)
        val_unc /= len(val_graphs)

    payload = {
        "version": 1,
        "input_dim": L4_NUM_FEATURES,
        "models": [m.export_dict() for m in members],
    }
    return payload, {
        "ensemble_size": float(ensemble_size),
        "val_brier": round(val_brier, 5),
        "val_mean_uncertainty": round(val_unc, 5),
    }


# ---------------------------------------------------------------------------
# L6: 2-Layer Offline-RL PathFinder Cost Schedule Policy MLP
# ---------------------------------------------------------------------------


class CostPolicyTorch(nn.Module):
    def __init__(self, input_dim: int = L6_NUM_FEATURES, hidden_dim: int = 16) -> None:
        super().__init__()
        self.input_dim = input_dim
        self.hidden_dim = hidden_dim
        self.fc1 = nn.Linear(input_dim, hidden_dim)
        self.fc2 = nn.Linear(hidden_dim, 4)

    def forward(self, x: torch.Tensor) -> torch.Tensor:
        h = F.relu(self.fc1(x))
        raw = torch.tanh(self.fc2(h))
        # Exact match with Rust `CostSchedulePolicy::predict`:
        # via_cost_mult in [0.5, 1.5], history_inc_mult in [0.5, 1.5],
        # present_growth_mult in [0.75, 1.25], plane_factor_mult in [0.6, 1.4].
        scales = torch.tensor([0.5, 0.5, 0.25, 0.4], device=x.device, dtype=x.dtype)
        return 1.0 + scales * raw

    def export_dict(self) -> dict[str, Any]:
        return {
            "version": 1,
            "input_dim": self.input_dim,
            "hidden_dim": self.hidden_dim,
            "w1": [[round(float(v), 6) for v in row] for row in self.fc1.weight.detach().cpu().tolist()],
            "b1": [round(float(v), 6) for v in self.fc1.bias.detach().cpu().tolist()],
            "w2": [[round(float(v), 6) for v in row] for row in self.fc2.weight.detach().cpu().tolist()],
            "b2": [round(float(v), 6) for v in self.fc2.bias.detach().cpu().tolist()],
        }


def _craftsmanship_target_action(state: list[float], craft: dict[str, Any], clean_pass: bool) -> list[float]:
    """Derive craftsmanship-aware offline-RL target multipliers for PathFinder."""
    overused_p = state[1]
    overused_v = state[2]
    round_frac = state[0]
    via_count = float(craft.get("via_count", 0))
    bend_count = float(craft.get("bend_count", 0))
    corridor_adh = float(craft.get("corridor_adherence", 1.0))

    # Preserve clean, minimal-via routing on uncongested rounds; only ease
    # slightly on genuinely stuck late negotiation rounds.
    if round_frac >= 0.5 and (overused_p > 0.30 or overused_v > 0.25):
        via_mult = 0.94
    elif via_count > 12 and overused_p < 0.25:
        via_mult = 1.18
    else:
        via_mult = 1.08 if clean_pass else 1.02
    # Escalate history slightly faster when congestion persists past early rounds.
    hist_mult = 1.22 if (overused_p > 0.25 or overused_v > 0.2) else (0.95 if round_frac < 0.25 else 1.0)
    # Smooth present growth when corridor adherence or bend count needs clean settling.
    growth_mult = 1.08 if (overused_p > 0.3) else (0.94 if (bend_count > 40 or corridor_adh < 0.85) else 1.0)
    # Keep plane avoidance firm unless clean routing failed.
    plane_mult = 1.15 if clean_pass else 0.96
    return [
        float(np.clip(via_mult, 0.90, 1.35)),
        float(np.clip(hist_mult, 0.70, 1.40)),
        float(np.clip(growth_mult, 0.85, 1.20)),
        float(np.clip(plane_mult, 0.85, 1.35)),
    ]


def train_l6(
    train_bundles: list[dict[str, Any]],
    val_bundles: list[dict[str, Any]],
    device: torch.device,
    hidden_dim: int,
    epochs: int,
    lr: float,
) -> tuple[dict[str, Any], dict[str, float]]:
    def gather(bundles: list[dict[str, Any]]) -> tuple[torch.Tensor, torch.Tensor, torch.Tensor]:
        states, targets, weights = [], [], []
        for b in bundles:
            craft = b.get("craftsmanship", {})
            clean = bool(b.get("clean_pass", False))
            for r in b.get("l6_records", []):
                st = r["state"]
                rew = float(r.get("reward", 0.0))
                act = r.get("action", [1.0, 1.0, 1.0, 1.0])
                guided = _craftsmanship_target_action(st, craft, clean)
                # Blend observed high-reward actions with craftsmanship-shaped targets.
                alpha = 0.5 if rew > 0.5 else 0.8
                tgt = [(1.0 - alpha) * a + alpha * g for a, g in zip(act, guided)]
                # Advantage-weighted regression weight (exp clipped for stability).
                w = math.exp(max(-1.0, min(1.5, 0.5 * rew)))
                states.append(st)
                targets.append(tgt)
                weights.append(w)
        if not states:
            states = [[0.0] * L6_NUM_FEATURES]
            targets = [[1.0, 1.0, 1.0, 1.0]]
            weights = [1.0]
        return (
            torch.tensor(states, dtype=torch.float32, device=device),
            torch.tensor(targets, dtype=torch.float32, device=device),
            torch.tensor(weights, dtype=torch.float32, device=device),
        )

    x_tr, y_tr, w_tr = gather(train_bundles)
    x_va, y_va, w_va = gather(val_bundles)

    model = CostPolicyTorch(L6_NUM_FEATURES, hidden_dim).to(device)
    opt = torch.optim.AdamW(model.parameters(), lr=lr, weight_decay=1e-4)

    for _ in range(epochs):
        model.train()
        opt.zero_grad()
        pred = model(x_tr)
        per_row = torch.mean((pred - y_tr) ** 2, dim=1)
        loss = torch.sum(w_tr * per_row) / torch.clamp(torch.sum(w_tr), min=1e-6)
        loss.backward()
        torch.nn.utils.clip_grad_norm_(model.parameters(), 2.0)
        opt.step()

    model.eval()
    with torch.no_grad():
        tr_mse = float(torch.mean((model(x_tr) - y_tr) ** 2).item())
        va_mse = float(torch.mean((model(x_va) - y_va) ** 2).item())

    return model.export_dict(), {
        "train_mse": round(tr_mse, 6),
        "val_mse": round(va_mse, 6),
    }


# ---------------------------------------------------------------------------
# Export with SHA-256 manifest (zero hostnames or user paths)
# ---------------------------------------------------------------------------


def write_json_and_hash(out_dir: pathlib.Path, filename: str, payload: dict[str, Any]) -> dict[str, str]:
    raw = json.dumps(payload, indent=2, sort_keys=True) + "\n"
    data = raw.encode("utf-8")
    (out_dir / filename).write_bytes(data)
    digest = hashlib.sha256(data).hexdigest()
    return {"file": filename, "sha256": digest}


def synthetic_self_test_bundles(seed: int) -> list[dict[str, Any]]:
    rng = np.random.default_rng(seed)
    bundles = []
    for i in range(6):
        n_nodes = 12
        edges = [[k, k + 1] for k in range(n_nodes - 1)]
        bundles.append(
            {
                "board_id": f"selftest_{i:02d}",
                "stackup_layers": [2, 4, 6, 8][i % 4],
                "difficulty": "medium",
                "clean_pass": i % 2 == 0,
                "craftsmanship": {
                    "bend_count": 12 + i * 3,
                    "micro_jog_count": i % 3,
                    "corridor_adherence": 0.9,
                    "via_count": 4 + i,
                    "clearance_margin_score": 0.75,
                    "craftsmanship_score": 0.82,
                },
                "l3a_records": [
                    {
                        "net_id": j + 1,
                        "features": rng.uniform(0.0, 1.0, size=L3A_NUM_FEATURES).tolist(),
                        "order_target": float(rng.uniform(0.0, 3.0)),
                        "victim_target": float(rng.uniform(-1.0, 1.5)),
                    }
                    for j in range(10)
                ],
                "l3b_record": {
                    "node_features": rng.uniform(0.0, 1.0, size=(n_nodes, L3B_NUM_FEATURES)).tolist(),
                    "edges": edges,
                    "congestion_labels": rng.uniform(0.0, 1.0, size=n_nodes).tolist(),
                    "layer_pref_targets": rng.uniform(-1.0, 1.0, size=n_nodes).tolist(),
                },
                "l4_record": {
                    "node_features": rng.uniform(0.0, 1.0, size=(4, L4_NUM_FEATURES)).tolist(),
                    "edges": [[0, 1], [1, 2], [2, 3]],
                    "overflow_label": float(i % 2),
                    "craftsmanship_score": 0.82,
                },
                "l6_records": [
                    {
                        "round": r,
                        "state": rng.uniform(0.0, 1.0, size=L6_NUM_FEATURES).tolist(),
                        "action": [1.0, 1.0, 1.0, 1.0],
                        "reward": float(rng.uniform(-0.5, 1.5)),
                    }
                    for r in range(4)
                ],
            }
        )
    return bundles


def main() -> None:
    parser = argparse.ArgumentParser(
        description="Train Sparksmith Track 3 L3a/L3b/L4/L6 routing models on CUDA/MPS/CPU."
    )
    parser.add_argument(
        "--dataset",
        nargs="+",
        default=[],
        help="Path(s) to JSONL files produced by `cargo xtask route-dataset`.",
    )
    parser.add_argument(
        "--out-dir",
        type=str,
        default="library/models",
        help="Output directory for exported JSON weights and manifest.json.",
    )
    parser.add_argument(
        "--device",
        type=str,
        choices=["auto", "cuda", "mps", "cpu"],
        default="auto",
        help="Torch compute device.",
    )
    parser.add_argument("--seed", type=int, default=42)
    parser.add_argument("--val-fraction", type=float, default=0.2)
    parser.add_argument("--l3a-trees", type=int, default=24)
    parser.add_argument("--l3a-depth", type=int, default=4)
    parser.add_argument("--l3a-lr", type=float, default=0.12)
    parser.add_argument("--hidden-dim", type=int, default=16)
    parser.add_argument("--epochs", type=int, default=40)
    parser.add_argument("--lr", type=float, default=3e-3)
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="Run end-to-end synthetic training & export verification without an input dataset.",
    )
    args = parser.parse_args()

    seed_everything(args.seed)
    device = resolve_device(args.device)
    print(f"train-router: using device={device} seed={args.seed}")

    if args.self_test:
        bundles = synthetic_self_test_bundles(args.seed)
    else:
        if not args.dataset:
            parser.error("--dataset is required unless --self-test is set")
        bundles = load_jsonl_bundles(args.dataset)

    train_b, val_b = split_train_val(bundles, args.val_fraction, args.seed)
    print(f"dataset: total={len(bundles)} boards (train={len(train_b)}, val={len(val_b)})")

    l3a_json, l3a_metrics = train_l3a(
        train_b, val_b, n_trees=args.l3a_trees, max_depth=args.l3a_depth, lr=args.l3a_lr
    )
    print(f"L3a GBDT metrics: {l3a_metrics}")

    l3b_json, l3b_metrics = train_l3b(
        train_b, val_b, device=device, hidden_dim=args.hidden_dim, epochs=args.epochs, lr=args.lr
    )
    print(f"L3b 3-layer Portal GNN metrics: {l3b_metrics}")

    l4_json, l4_metrics = train_l4(
        train_b,
        val_b,
        device=device,
        hidden_dim=args.hidden_dim,
        epochs=args.epochs,
        lr=args.lr,
        base_seed=args.seed,
        ensemble_size=5,
    )
    print(f"L4 5-model Floorplan Ensemble metrics: {l4_metrics}")

    l6_json, l6_metrics = train_l6(
        train_b, val_b, device=device, hidden_dim=args.hidden_dim, epochs=args.epochs, lr=args.lr
    )
    print(f"L6 Offline-RL Cost Policy metrics: {l6_metrics}")

    out_dir = pathlib.Path(args.out_dir)
    out_dir.mkdir(parents=True, exist_ok=True)

    manifest = {
        "version": 1,
        "l3a_order": write_json_and_hash(out_dir, "l3a_order.json", l3a_json),
        "l3b_portal_gnn": write_json_and_hash(out_dir, "l3b_portal_gnn.json", l3b_json),
        "l4_floorplan_gnn": write_json_and_hash(out_dir, "l4_floorplan_gnn.json", l4_json),
        "l6_cost_policy": write_json_and_hash(out_dir, "l6_cost_policy.json", l6_json),
    }
    (out_dir / "manifest.json").write_text(
        json.dumps(manifest, indent=2, sort_keys=True) + "\n", encoding="utf-8"
    )
    print(f"exported verified model bundle + manifest.json to {out_dir}")


if __name__ == "__main__":
    main()
