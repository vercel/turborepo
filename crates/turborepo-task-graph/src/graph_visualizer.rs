//! Graph visualization output for task graphs.
//!
//! This module provides functionality to render task graphs in various formats:
//! - DOT format (Graphviz)
//! - SVG (rendered natively via a layered DAG layout)
//! - Mermaid format
//! - HTML with embedded Viz.js
//!
//! The `write_graph` function orchestrates graph output based on `GraphOpts`,
//! supporting stdout, file output, and graphviz binary execution.

use std::{
    collections::VecDeque,
    fmt::Write as _,
    fs::OpenOptions,
    io::{self, Write},
    process::{Command, Stdio},
};

use petgraph::{
    Graph,
    visit::{EdgeRef, NodeIndexable},
};
use thiserror::Error;
use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf};
use turborepo_types::GraphOpts;
use which::which;

use crate::{Built, TaskDefinitionInfo, TaskGraph, TaskNode};

/// Errors that can occur during graph visualization.
#[derive(Debug, Error)]
pub enum Error {
    #[error("Failed to produce graph output: {0}")]
    GraphOutput(#[source] std::io::Error),
    #[error("Invalid graph filename {raw_filename}: {reason}")]
    InvalidFilename {
        raw_filename: String,
        reason: String,
    },
    #[error("Failed to spawn graphviz (dot): {0}")]
    Graphviz(io::Error),
}

/// Trait for spawning child processes, allowing callers to provide their own
/// implementation (e.g., for process management integration).
pub trait ChildSpawner {
    /// The type representing a spawned child process.
    type Child: ChildProcess;

    /// Spawn a command and return a handle to the child process.
    fn spawn(&self, command: Command) -> Result<Self::Child, io::Error>;
}

/// Trait for interacting with a spawned child process.
pub trait ChildProcess {
    /// Take ownership of the child's stdin.
    fn take_stdin(&self) -> Option<Box<dyn Write + Send>>;

    /// Wait for the child process to exit.
    fn wait(&self) -> Result<(), io::Error>;
}

/// A no-op child spawner that returns an error.
/// Used when graphviz integration is not available.
pub struct NoOpSpawner;

impl ChildSpawner for NoOpSpawner {
    type Child = NoOpChild;

    fn spawn(&self, _command: Command) -> Result<Self::Child, io::Error> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Child spawning not supported in this context",
        ))
    }
}

/// A no-op child process (never actually created).
pub struct NoOpChild;

impl ChildProcess for NoOpChild {
    fn take_stdin(&self) -> Option<Box<dyn Write + Send>> {
        None
    }

    fn wait(&self) -> Result<(), io::Error> {
        Ok(())
    }
}

/// Callback type for printing graphviz warning.
pub type GraphvizWarningFn = Box<dyn Fn() -> Result<(), io::Error>>;

/// Write the task graph to the specified output.
///
/// # Arguments
/// * `graph_opts` - The output target (stdout, file, or auto-detect)
/// * `engine` - The task engine containing the graph
/// * `single_package` - Whether this is a single-package repository
/// * `cwd` - The current working directory for resolving relative paths
/// * `spawner` - A child spawner for running graphviz
/// * `graphviz_warning` - Optional callback to print a warning when graphviz is
///   not installed
/// * `on_file_written` - Optional callback invoked when a file is successfully
///   written
pub fn write_graph<T: TaskDefinitionInfo + Clone, S: ChildSpawner>(
    graph_opts: &GraphOpts,
    engine: &TaskGraph<Built, T>,
    single_package: bool,
    cwd: &AbsoluteSystemPath,
    spawner: &S,
    graphviz_warning: Option<GraphvizWarningFn>,
    on_file_written: Option<&dyn Fn(&AbsoluteSystemPath)>,
) -> Result<(), Error> {
    match graph_opts {
        GraphOpts::Stdout => render_dot_graph(turborepo_stdio::stdout(), engine, single_package)?,
        GraphOpts::File(raw_filename) => {
            let (filename, extension) = filename_and_extension(cwd, raw_filename)?;
            if extension == "mermaid" {
                render_mermaid_graph(&filename, engine, single_package)?;
            } else if extension == "html" {
                render_html(&filename, engine, single_package)?;
            } else if extension == "svg" {
                render_svg(&filename, engine, single_package)?;
            } else if extension == "dot" {
                let mut opts = OpenOptions::new();
                opts.truncate(true).create(true).write(true);
                let file = filename
                    .open_with_options(opts)
                    .map_err(Error::GraphOutput)?;
                render_dot_graph(file, engine, single_package)?;
            } else if let Ok(dot_path) = which("dot") {
                let mut cmd = Command::new(dot_path);
                cmd.stdin(Stdio::piped())
                    .args(["-T", extension.as_str(), "-o", filename.as_str()])
                    .current_dir(cwd);
                let child = spawner.spawn(cmd).map_err(Error::Graphviz)?;
                let stdin = child.take_stdin().ok_or_else(|| {
                    Error::GraphOutput(io::Error::other("graphviz process did not provide stdin"))
                })?;
                render_dot_graph(stdin, engine, single_package)?;
                child.wait().map_err(Error::Graphviz)?;
            } else {
                if let Some(warning_fn) = graphviz_warning {
                    warning_fn().map_err(Error::GraphOutput)?;
                }
                render_dot_graph(turborepo_stdio::stdout(), engine, single_package)?;
            }
            if let Some(callback) = on_file_written {
                callback(&filename);
            }
        }
    }
    Ok(())
}

fn render_mermaid_graph<T: TaskDefinitionInfo + Clone>(
    filename: &AbsoluteSystemPath,
    engine: &TaskGraph<Built, T>,
    single_package: bool,
) -> Result<(), Error> {
    let mut opts = OpenOptions::new();
    opts.truncate(true).create(true).write(true);
    let file = filename
        .open_with_options(opts)
        .map_err(Error::GraphOutput)?;
    engine
        .mermaid_graph(file, single_package)
        .map_err(Error::GraphOutput)
}

fn render_dot_graph<W: io::Write, T: TaskDefinitionInfo + Clone>(
    writer: W,
    engine: &TaskGraph<Built, T>,
    single_package: bool,
) -> Result<(), Error> {
    engine
        .dot_graph(writer, single_package)
        .map_err(Error::GraphOutput)
}

const HTML_PREFIX: &str = r#"
<!DOCTYPE html>
<html>
<head>
  <meta charset="utf-8">
  <title>Graph</title>
</head>
<body>
  <script src="https://cdn.jsdelivr.net/npm/viz.js@2.1.2-pre.1/viz.js"></script>
  <script src="https://cdn.jsdelivr.net/npm/viz.js@2.1.2-pre.1/full.render.js"></script>
  <script>
"#;
const HTML_SUFFIX: &str = r#"
  </script>
</body>
</html>
"#;

fn render_html<T: TaskDefinitionInfo + Clone>(
    filename: &AbsoluteSystemPath,
    engine: &TaskGraph<Built, T>,
    single_package: bool,
) -> Result<(), Error> {
    let mut opts = OpenOptions::new();
    opts.truncate(true).create(true).write(true);
    let mut file = filename
        .open_with_options(opts)
        .map_err(Error::GraphOutput)?;
    let mut graph_buffer = Vec::new();
    render_dot_graph(&mut graph_buffer, engine, single_package)?;
    let graph_string = String::from_utf8(graph_buffer)
        .map_err(|err| Error::GraphOutput(io::Error::new(io::ErrorKind::InvalidData, err)))?;
    let graph_json = html_safe_json_string(&graph_string);

    file.write_all(HTML_PREFIX.as_bytes())
        .map_err(Error::GraphOutput)?;
    write!(
        &mut file,
        "const s = {graph_json}.replace(/\\_\\_\\_ROOT\\_\\_\\_/g, \
         \"Root\").replace(/\\[root\\]/g, \"\");new Viz().renderSVGElement(s).then(el => \
         document.body.appendChild(el)).catch(e => console.error(e));"
    )
    .map_err(Error::GraphOutput)?;
    file.write_all(HTML_SUFFIX.as_bytes())
        .map_err(Error::GraphOutput)?;
    Ok(())
}

fn html_safe_json_string(value: &str) -> String {
    serde_json::to_string(value)
        .unwrap_or_else(|_| "\"\"".to_string())
        .replace('<', "\\u003C")
        .replace('>', "\\u003E")
        .replace('&', "\\u0026")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

const FONT_SIZE: f64 = 12.0;
const CHAR_WIDTH: f64 = 7.2;
const PAD_X: f64 = 10.0;
const MIN_NODE_WIDTH: f64 = 44.0;
const NODE_HEIGHT: f64 = 28.0;
const H_GAP: f64 = 32.0;
const V_GAP: f64 = 56.0;
const MARGIN: f64 = 24.0;
const BARYCENTER_SWEEPS: usize = 4;

fn render_svg<T: TaskDefinitionInfo + Clone>(
    filename: &AbsoluteSystemPath,
    engine: &TaskGraph<Built, T>,
    single_package: bool,
) -> Result<(), Error> {
    let svg_content = render_svg_string(engine.task_graph(), |node| match (single_package, node) {
        (_, TaskNode::Root) => node.to_string(),
        (true, TaskNode::Task(task)) => task.task().to_string(),
        (false, TaskNode::Task(_)) => node.to_string(),
    });

    let mut opts = OpenOptions::new();
    opts.truncate(true).create(true).write(true);
    let mut file = filename
        .open_with_options(opts)
        .map_err(Error::GraphOutput)?;
    file.write_all(svg_content.as_bytes())
        .map_err(Error::GraphOutput)?;
    Ok(())
}

fn escape_xml(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Assigns every node to a rank using longest-path layering. Cyclic edges are
/// broken by falling back to node order for nodes Kahn's algorithm cannot
/// reach.
fn assign_ranks(n: usize, succs: &[Vec<usize>], preds: &[Vec<usize>]) -> (Vec<usize>, Vec<usize>) {
    let mut indegree: Vec<usize> = (0..n).map(|v| preds[v].len()).collect();
    let mut queue: VecDeque<usize> = (0..n).filter(|&v| indegree[v] == 0).collect();
    let mut order = Vec::with_capacity(n);
    while let Some(u) = queue.pop_front() {
        order.push(u);
        for &v in &succs[u] {
            indegree[v] -= 1;
            if indegree[v] == 0 {
                queue.push_back(v);
            }
        }
    }
    if order.len() < n {
        let mut seen = vec![false; n];
        for &u in &order {
            seen[u] = true;
        }
        for (u, was_seen) in seen.iter().enumerate() {
            if !was_seen {
                order.push(u);
            }
        }
    }

    let mut order_pos = vec![0usize; n];
    for (pos, &u) in order.iter().enumerate() {
        order_pos[u] = pos;
    }
    let mut rank = vec![0usize; n];
    for &u in &order {
        for &v in &succs[u] {
            if order_pos[v] > order_pos[u] {
                rank[v] = rank[v].max(rank[u] + 1);
            }
        }
    }
    (order, rank)
}

fn order_layers(layers: &mut [Vec<usize>], preds: &[Vec<usize>], succs: &[Vec<usize>]) {
    let mut layer_pos = vec![0usize; preds.len()];
    for layer in layers.iter() {
        for (pos, &v) in layer.iter().enumerate() {
            layer_pos[v] = pos;
        }
    }

    for _ in 0..BARYCENTER_SWEEPS {
        for r in 1..layers.len() {
            let mut keyed: Vec<(f64, usize)> = layers[r]
                .iter()
                .map(|&v| {
                    let (sum, count) = preds[v].iter().fold((0.0, 0usize), |(sum, count), &u| {
                        (sum + layer_pos[u] as f64, count + 1)
                    });
                    let key = if count > 0 {
                        sum / count as f64
                    } else {
                        layer_pos[v] as f64
                    };
                    (key, v)
                })
                .collect();
            keyed.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
            layers[r] = keyed.into_iter().map(|(_, v)| v).collect();
            for (pos, &v) in layers[r].iter().enumerate() {
                layer_pos[v] = pos;
            }
        }
        for r in (0..layers.len().saturating_sub(1)).rev() {
            let mut keyed: Vec<(f64, usize)> = layers[r]
                .iter()
                .map(|&v| {
                    let (sum, count) = succs[v].iter().fold((0.0, 0usize), |(sum, count), &u| {
                        (sum + layer_pos[u] as f64, count + 1)
                    });
                    let key = if count > 0 {
                        sum / count as f64
                    } else {
                        layer_pos[v] as f64
                    };
                    (key, v)
                })
                .collect();
            keyed.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
            layers[r] = keyed.into_iter().map(|(_, v)| v).collect();
            for (pos, &v) in layers[r].iter().enumerate() {
                layer_pos[v] = pos;
            }
        }
    }
}

fn render_svg_string<N>(graph: &Graph<N, ()>, display_node: impl Fn(&N) -> String) -> String {
    let node_indices: Vec<_> = graph.node_indices().collect();
    let n = node_indices.len();
    if n == 0 {
        return String::from(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<svg \
             xmlns=\"http://www.w3.org/2000/svg\" width=\"0\" height=\"0\"></svg>\n",
        );
    }

    let mut slot_of = vec![usize::MAX; graph.node_bound()];
    for (slot, &idx) in node_indices.iter().enumerate() {
        slot_of[idx.index()] = slot;
    }
    let mut succs: Vec<Vec<usize>> = vec![Vec::new(); n];
    for edge in graph.edge_references() {
        let u = slot_of[edge.source().index()];
        let v = slot_of[edge.target().index()];
        if u != usize::MAX && v != usize::MAX && u != v {
            succs[u].push(v);
        }
    }
    for list in &mut succs {
        list.sort_unstable();
        list.dedup();
    }
    let mut preds = vec![Vec::new(); n];
    for (u, list) in succs.iter().enumerate() {
        for &v in list {
            preds[v].push(u);
        }
    }

    let (order, rank) = assign_ranks(n, &succs, &preds);
    let max_rank = rank.iter().copied().max().unwrap_or(0);
    let mut layers: Vec<Vec<usize>> = vec![Vec::new(); max_rank + 1];
    for &u in &order {
        layers[rank[u]].push(u);
    }
    order_layers(&mut layers, &preds, &succs);

    let labels: Vec<String> = node_indices
        .iter()
        .map(|&idx| display_node(&graph[idx]))
        .collect();
    let widths: Vec<f64> = labels
        .iter()
        .map(|label| (label.chars().count() as f64 * CHAR_WIDTH + 2.0 * PAD_X).max(MIN_NODE_WIDTH))
        .collect();
    let layer_widths: Vec<f64> = layers
        .iter()
        .map(|layer| {
            let nodes: f64 = layer.iter().map(|&v| widths[v]).sum();
            nodes + H_GAP * layer.len().saturating_sub(1) as f64
        })
        .collect();
    let content_width = layer_widths.iter().copied().fold(0.0, f64::max);
    let svg_width = content_width + 2.0 * MARGIN;
    let svg_height = 2.0 * MARGIN + (max_rank + 1) as f64 * NODE_HEIGHT + max_rank as f64 * V_GAP;

    let mut xs = vec![0.0; n];
    let mut ys = vec![0.0; n];
    for (r, layer) in layers.iter().enumerate() {
        let mut x = MARGIN + (content_width - layer_widths[r]) / 2.0;
        let y = MARGIN + r as f64 * (NODE_HEIGHT + V_GAP);
        for &v in layer {
            xs[v] = x;
            ys[v] = y;
            x += widths[v] + H_GAP;
        }
    }

    let mut out = String::new();
    let _ = writeln!(
        out,
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<svg xmlns=\"http://www.w3.org/2000/svg\" \
         width=\"{svg_width:.0}\" height=\"{svg_height:.0}\" viewBox=\"0 0 {svg_width:.0} \
         {svg_height:.0}\">"
    );
    out.push_str(
        "<defs><marker id=\"arrow\" markerWidth=\"8\" markerHeight=\"8\" refX=\"7\" refY=\"4\" \
         orient=\"auto\"><path d=\"M0,0 L8,4 L0,8 z\" fill=\"#333333\"/></marker></defs>\n",
    );
    out.push_str("<g stroke=\"#333333\" fill=\"none\" marker-end=\"url(#arrow)\">\n");
    for (u, list) in succs.iter().enumerate() {
        for &v in list {
            let sx = xs[u] + widths[u] / 2.0;
            let sy = ys[u] + NODE_HEIGHT;
            let tx = xs[v] + widths[v] / 2.0;
            let ty = ys[v];
            if rank[v] > rank[u] {
                let mid_y = (sy + ty) / 2.0;
                let _ = writeln!(
                    out,
                    "<path d=\"M{sx:.1},{sy:.1} C{sx:.1},{mid_y:.1} {tx:.1},{mid_y:.1} \
                     {tx:.1},{ty:.1}\"/>"
                );
            } else {
                let _ = writeln!(
                    out,
                    "<path d=\"M{sx:.1},{sy:.1} L{tx:.1},{ty:.1}\" stroke=\"#999999\"/>"
                );
            }
        }
    }
    out.push_str("</g>\n");
    let _ = writeln!(
        out,
        "<g font-family=\"monospace\" font-size=\"{FONT_SIZE}\" fill=\"#000000\" \
         text-anchor=\"middle\">"
    );
    for v in 0..n {
        let _ = writeln!(
            out,
            "<rect x=\"{:.1}\" y=\"{:.1}\" width=\"{:.1}\" height=\"{NODE_HEIGHT:.1}\" rx=\"4\" \
             fill=\"#ffffff\" stroke=\"#333333\"/>",
            xs[v], ys[v], widths[v]
        );
    }
    for v in 0..n {
        let _ = writeln!(
            out,
            "<text x=\"{:.1}\" y=\"{:.1}\" dominant-baseline=\"central\">{}</text>",
            xs[v] + widths[v] / 2.0,
            ys[v] + NODE_HEIGHT / 2.0,
            escape_xml(&labels[v])
        );
    }
    out.push_str("</g>\n</svg>\n");
    out
}

fn filename_and_extension(
    cwd: &AbsoluteSystemPath,
    raw_filename: &str,
) -> Result<(AbsoluteSystemPathBuf, String), Error> {
    let graph_file = AbsoluteSystemPathBuf::from_unknown(cwd, raw_filename);
    if let Some(extension) = graph_file.extension() {
        let extension = extension.to_string();
        Ok((graph_file, extension))
    } else {
        let extension = "jpg".to_string();
        let filename = graph_file
            .file_name()
            .ok_or_else(|| Error::InvalidFilename {
                raw_filename: raw_filename.to_string(),
                reason: "Cannot get filename from path".to_string(),
            })?;
        let jpg_filename = format!("{filename}.{extension}");
        let jpg_graph_file = graph_file
            .parent()
            .ok_or_else(|| Error::InvalidFilename {
                raw_filename: raw_filename.to_string(),
                reason: "Cannot get parent of output file".to_string(),
            })?
            .join_component(&jpg_filename);
        Ok((jpg_graph_file, extension))
    }
}

#[cfg(test)]
mod tests {
    use petgraph::Graph;

    use super::{escape_xml, html_safe_json_string, render_svg_string};

    #[test]
    fn html_safe_json_string_escapes_script_data() {
        assert_eq!(
            html_safe_json_string("` ${globalThis.alert(1)} </script> & \u{2028}\u{2029}"),
            r#""` ${globalThis.alert(1)} \u003C/script\u003E \u0026 \u2028\u2029""#
        );
    }

    #[test]
    fn escape_xml_escapes_markup_characters() {
        assert_eq!(escape_xml("a&b<c>\"d'"), "a&amp;b&lt;c&gt;&quot;d&apos;");
    }

    #[test]
    fn renders_nodes_edges_and_escaped_labels() {
        let mut graph = Graph::new();
        let root = graph.add_node("___ROOT___");
        let build = graph.add_node("web#build");
        let test = graph.add_node("a&b<c>");
        graph.add_edge(build, root, ());
        graph.add_edge(test, root, ());
        graph.add_edge(build, test, ());

        let svg = render_svg_string(&graph, |label| label.to_string());
        assert!(svg.starts_with("<?xml version=\"1.0\""));
        assert!(svg.contains("<svg xmlns=\"http://www.w3.org/2000/svg\""));
        assert!(svg.contains(">web#build</text>"));
        assert!(svg.contains(">a&amp;b&lt;c&gt;</text>"));
        assert!(svg.contains(">___ROOT___</text>"));
        assert_eq_count(&svg, "<rect ", 3);
        assert_eq_count(&svg, " C", 3);
        assert!(svg.contains("marker-end=\"url(#arrow)\""));
    }

    #[test]
    fn layers_follow_dependency_direction() {
        let mut graph = Graph::new();
        let a = graph.add_node("a");
        let b = graph.add_node("b");
        let c = graph.add_node("c");
        graph.add_edge(a, b, ());
        graph.add_edge(b, c, ());

        let svg = render_svg_string(&graph, |label| label.to_string());
        let ys: Vec<f64> = rect_ys(&svg);
        assert_eq!(ys.len(), 3);
        assert!(ys[0] < ys[1] && ys[1] < ys[2], "expected a->b->c ranks");
    }

    #[test]
    fn handles_cycles_without_looping() {
        let mut graph = Graph::new();
        let a = graph.add_node("a");
        let b = graph.add_node("b");
        let c = graph.add_node("c");
        graph.add_edge(a, b, ());
        graph.add_edge(b, c, ());
        graph.add_edge(c, a, ());

        let svg = render_svg_string(&graph, |label| label.to_string());
        assert_eq_count(&svg, "<rect ", 3);
        assert!(
            svg.contains(">a</text>") && svg.contains(">b</text>") && svg.contains(">c</text>")
        );
        let ys = rect_ys(&svg);
        assert!(ys.iter().all(|y| y.is_finite()));
    }

    #[test]
    fn empty_graph_renders_empty_svg() {
        let graph: Graph<&str, ()> = Graph::new();
        let svg = render_svg_string(&graph, |label| label.to_string());
        assert!(svg.contains("width=\"0\" height=\"0\""));
    }

    fn assert_eq_count(haystack: &str, needle: &str, expected: usize) {
        assert_eq!(haystack.matches(needle).count(), expected);
    }

    fn rect_ys(svg: &str) -> Vec<f64> {
        svg.split("<rect ")
            .skip(1)
            .filter_map(|part| {
                let y = part.split("y=\"").nth(1)?.split('"').next()?;
                y.parse().ok()
            })
            .collect()
    }
}
