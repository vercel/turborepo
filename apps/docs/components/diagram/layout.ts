/**
 * DAG layout engine for flowchart diagrams.
 *
 * Adapted from the devtools layout algorithm. Positions nodes by dependency
 * depth — root nodes at the start, downstream nodes further along the
 * primary axis (which depends on graph direction).
 */

import type { Edge, Node } from "reactflow";
import type { FlowDirection, FlowSubgraph } from "./parse-flowchart";

const NODE_HEIGHT = 52;
const MIN_NODE_WIDTH = 120;
const MAX_NODE_WIDTH = 220;
const CHAR_WIDTH = 7.5;
const PADDING = 40;
const VERTICAL_SPACING = 36;
const HORIZONTAL_SPACING = 60;
const SUBGRAPH_PADDING = 24;

function estimateNodeWidth(label: string): number {
  const textWidth = label.length * CHAR_WIDTH + PADDING;
  return Math.min(MAX_NODE_WIDTH, Math.max(MIN_NODE_WIDTH, textWidth));
}

export function calculateDepths(
  nodeIds: Set<string>,
  edges: Edge[]
): Map<string, number> {
  const outgoing = new Map<string, string[]>();
  const incoming = new Map<string, string[]>();

  for (const { source, target } of edges) {
    if (!nodeIds.has(source) || !nodeIds.has(target)) {
      continue;
    }
    const targets = outgoing.get(source);
    if (targets) {
      targets.push(target);
    } else {
      outgoing.set(source, [target]);
    }
    const sources = incoming.get(target);
    if (sources) {
      sources.push(source);
    } else {
      incoming.set(target, [source]);
    }
  }

  // Condense strongly connected components with iterative Kosaraju passes so
  // dependency cycles become single DAG nodes without unbounded traversal.
  const visited = new Set<string>();
  const finishOrder: string[] = [];
  for (const start of nodeIds) {
    if (visited.has(start)) {
      continue;
    }
    visited.add(start);
    const stack: Array<{ id: string; nextNeighbor: number }> = [
      { id: start, nextNeighbor: 0 }
    ];
    while (stack.length > 0) {
      const frame = stack[stack.length - 1];
      const neighbors = outgoing.get(frame.id) ?? [];
      if (frame.nextNeighbor < neighbors.length) {
        const neighbor = neighbors[frame.nextNeighbor];
        frame.nextNeighbor += 1;
        if (!visited.has(neighbor)) {
          visited.add(neighbor);
          stack.push({ id: neighbor, nextNeighbor: 0 });
        }
      } else {
        stack.pop();
        finishOrder.push(frame.id);
      }
    }
  }

  const componentOf = new Map<string, number>();
  let componentCount = 0;
  for (let index = finishOrder.length - 1; index >= 0; index -= 1) {
    const start = finishOrder[index];
    if (componentOf.has(start)) {
      continue;
    }
    componentOf.set(start, componentCount);
    const stack: string[] = [start];
    let cursor = 0;
    while (cursor < stack.length) {
      const current = stack[cursor];
      cursor += 1;
      for (const source of incoming.get(current) ?? []) {
        if (!componentOf.has(source)) {
          componentOf.set(source, componentCount);
          stack.push(source);
        }
      }
    }
    componentCount += 1;
  }

  // Longest-path depths over the condensation DAG. Each component has one
  // depth, which keeps cycle members together and bounds work plus queued
  // memory to O(V + E).
  const componentEdges = new Map<number, number[]>();
  const indegree = new Array<number>(componentCount).fill(0);
  for (const { source, target } of edges) {
    const from = componentOf.get(source);
    const to = componentOf.get(target);
    if (from === undefined || to === undefined || from === to) {
      continue;
    }
    const targets = componentEdges.get(from);
    if (targets) {
      targets.push(to);
    } else {
      componentEdges.set(from, [to]);
    }
    indegree[to] += 1;
  }

  const componentDepths = new Array<number>(componentCount).fill(0);
  const queue: number[] = [];
  for (let component = 0; component < componentCount; component += 1) {
    if (indegree[component] === 0) {
      queue.push(component);
    }
  }
  let cursor = 0;
  while (cursor < queue.length) {
    const current = queue[cursor];
    cursor += 1;
    const nextDepth = componentDepths[current] + 1;
    for (const target of componentEdges.get(current) ?? []) {
      if (componentDepths[target] < nextDepth) {
        componentDepths[target] = nextDepth;
      }
      indegree[target] -= 1;
      if (indegree[target] === 0) {
        queue.push(target);
      }
    }
  }

  const depths = new Map<string, number>();
  for (const id of nodeIds) {
    depths.set(id, componentDepths[componentOf.get(id) ?? 0]);
  }
  return depths;
}

export interface LayoutResult {
  nodes: Node[];
  edges: Edge[];
  width: number;
  height: number;
}

export function layoutFlowchart(
  nodes: Node[],
  edges: Edge[],
  direction: FlowDirection,
  subgraphs: FlowSubgraph[] = []
): LayoutResult {
  if (nodes.length === 0) {
    return { nodes: [], edges: [], width: 0, height: 0 };
  }

  const isHorizontal = direction === "LR" || direction === "RL";
  const isReversed = direction === "RL" || direction === "BT";

  const nodeIds = new Set(nodes.map((n) => n.id));
  const depths = calculateDepths(nodeIds, edges);

  // Group nodes by depth
  const byDepth = new Map<number, { node: Node; width: number }[]>();
  for (const node of nodes) {
    const depth = depths.get(node.id) ?? 0;
    const width = estimateNodeWidth(node.data?.label ?? node.id);
    const list = byDepth.get(depth);
    if (list) {
      list.push({ node, width });
    } else {
      byDepth.set(depth, [{ node, width }]);
    }
  }

  const sortedDepths = Array.from(byDepth.keys()).sort((a, b) => a - b);

  // Track subgraph bounding boxes for background rendering
  const subgraphNodeSets = new Map<string, Set<string>>();
  for (const sg of subgraphs) {
    subgraphNodeSets.set(sg.id, new Set(sg.nodeIds));
  }

  const positions = new Map<string, { x: number; y: number; width: number }>();

  if (isHorizontal) {
    // LR/RL: depth advances along X, nodes at same depth stack vertically
    let currentX = 0;

    for (const depth of sortedDepths) {
      const nodesAtDepth = byDepth.get(depth) ?? [];
      let currentY = 0;
      let maxWidth = 0;

      for (const { node, width } of nodesAtDepth) {
        positions.set(node.id, { x: currentX, y: currentY, width });
        currentY += NODE_HEIGHT + VERTICAL_SPACING;
        maxWidth = Math.max(maxWidth, width);
      }

      currentX += maxWidth + HORIZONTAL_SPACING;
    }
  } else {
    // TD/TB/BT: depth advances along Y, nodes at same depth go horizontally
    let currentY = 0;

    for (const depth of sortedDepths) {
      const nodesAtDepth = byDepth.get(depth) ?? [];
      const totalWidth = nodesAtDepth.reduce(
        (sum, n) => sum + n.width + HORIZONTAL_SPACING,
        -HORIZONTAL_SPACING
      );
      let currentX = -totalWidth / 2;

      for (const { node, width } of nodesAtDepth) {
        positions.set(node.id, { x: currentX, y: currentY, width });
        currentX += width + HORIZONTAL_SPACING;
      }

      currentY += NODE_HEIGHT + VERTICAL_SPACING;
    }
  }

  // Apply positions and optionally reverse
  let maxX = 0;
  let maxY = 0;
  let minX = Infinity;

  const layoutedNodes = nodes.map((node) => {
    const pos = positions.get(node.id) ?? { x: 0, y: 0, width: MIN_NODE_WIDTH };
    maxX = Math.max(maxX, pos.x + pos.width);
    maxY = Math.max(maxY, pos.y + NODE_HEIGHT);
    minX = Math.min(minX, pos.x);
    return {
      ...node,
      position: { x: pos.x, y: pos.y },
      style: {
        ...node.style,
        width: pos.width,
        height: NODE_HEIGHT
      }
    };
  });

  // Normalize positions so nothing is negative
  if (minX < 0) {
    for (const node of layoutedNodes) {
      node.position.x -= minX;
    }
    maxX -= minX;
  }

  if (isReversed) {
    if (isHorizontal) {
      for (const node of layoutedNodes) {
        node.position.x =
          maxX -
          node.position.x -
          ((node.style?.width as number) ?? MIN_NODE_WIDTH);
      }
    } else {
      for (const node of layoutedNodes) {
        node.position.y = maxY - node.position.y - NODE_HEIGHT;
      }
    }
  }

  return {
    nodes: layoutedNodes,
    edges,
    width: maxX + SUBGRAPH_PADDING,
    height: maxY + SUBGRAPH_PADDING
  };
}
