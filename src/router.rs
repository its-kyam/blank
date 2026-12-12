//! Segment-trie router used by Blank's synchronous server.
//!
//! Route registrations share trie nodes by path segment. Literal segments are tried
//! before parameters, and parameters before catch-all segments. The router owns the
//! route handlers; request matching returns decoded parameters alongside the selected
//! handler or the allowed-method list.

use crate::server::{BlankReq, BlankRes};
use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

pub(crate) type Handler = Arc<dyn Fn(&BlankReq, &mut BlankRes) + Send + Sync + 'static>;
pub(crate) type AsyncHandler =
    Arc<dyn Fn(BlankReq, BlankRes) -> Pin<Box<dyn Future<Output = BlankRes> + Send>> + Send + Sync>;

#[derive(Clone)]
pub(crate) struct Router {
    root: Node,
    route_count: usize,
}

#[derive(Clone)]
struct Node {
    static_children: HashMap<String, Node>,
    parameter: Option<ParameterEdge>,
    catch_all: Option<ParameterEdge>,
    handlers: RouteHandlers,
}

#[derive(Clone)]
struct ParameterEdge {
    name: String,
    node: Box<Node>,
}

#[derive(Clone, Default)]
struct RouteHandlers {
    any_method: Option<RegisteredHandler>,
    methods: HashMap<String, RegisteredHandler>,
}

#[derive(Clone)]
enum RegisteredHandler {
    Sync(Handler),
    Async(AsyncHandler),
}

pub(crate) enum RouteMatch {
    View {
        view: Handler,
        params: HashMap<String, String>,
    },
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    AsyncView {
        view: AsyncHandler,
        params: HashMap<String, String>,
    },
    MethodNotAllowed {
        allowed: Vec<String>,
        params: HashMap<String, String>,
    },
    NotFound,
}

pub(crate) fn async_handler<F, Fut>(view: F) -> AsyncHandler
where
    F: Fn(BlankReq, BlankRes) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = BlankRes> + Send + 'static,
{
    Arc::new(move |request, response| {
        Box::pin(view(request, response))
            as Pin<Box<dyn Future<Output = BlankRes> + Send + 'static>>
    })
}

impl Node {
    fn new() -> Self {
        Self {
            static_children: HashMap::new(),
            parameter: None,
            catch_all: None,
            handlers: RouteHandlers::default(),
        }
    }

    fn is_empty(&self) -> bool {
        self.handlers.is_empty()
            && self.static_children.is_empty()
            && self.parameter.is_none()
            && self.catch_all.is_none()
    }
}

impl RouteHandlers {
    fn is_empty(&self) -> bool {
        self.any_method.is_none() && self.methods.is_empty()
    }

    fn len(&self) -> usize {
        usize::from(self.any_method.is_some()) + self.methods.len()
    }
}

impl Default for Router {
    fn default() -> Self {
        Self {
            root: Node::new(),
            route_count: 0,
        }
    }
}

impl Router {
    pub(crate) fn add_any(&mut self, path: &str, view: Handler) {
        let handlers = self.insert_path(path);
        if handlers
            .any_method
            .replace(RegisteredHandler::Sync(view))
            .is_none()
        {
            self.route_count += 1;
        }
    }

    pub(crate) fn add_async_any(&mut self, path: &str, view: AsyncHandler) {
        let handlers = self.insert_path(path);
        if handlers
            .any_method
            .replace(RegisteredHandler::Async(view))
            .is_none()
        {
            self.route_count += 1;
        }
    }

    pub(crate) fn add_method(&mut self, path: &str, method: &str, view: Handler) {
        let handlers = self.insert_path(path);
        if handlers
            .methods
            .insert(method.to_string(), RegisteredHandler::Sync(view))
            .is_none()
        {
            self.route_count += 1;
        }
    }

    pub(crate) fn add_async_method(&mut self, path: &str, method: &str, view: AsyncHandler) {
        let handlers = self.insert_path(path);
        if handlers
            .methods
            .insert(method.to_string(), RegisteredHandler::Async(view))
            .is_none()
        {
            self.route_count += 1;
        }
    }

    pub(crate) fn has_path(&self, path: &str) -> bool {
        self.node_for_pattern(path)
            .is_some_and(|node| !node.handlers.is_empty())
    }

    pub(crate) fn remove_path(&mut self, path: &str) -> bool {
        let removed = remove_path(&mut self.root, &route_segments(path), 0);
        self.route_count -= removed;
        removed > 0
    }

    pub(crate) fn clear(&mut self) {
        self.root = Node::new();
        self.route_count = 0;
    }

    pub(crate) fn route_count(&self) -> usize {
        self.route_count
    }

    pub(crate) fn resolve(&self, path: &str, method: &str) -> Result<RouteMatch, ()> {
        let segments = route_segments(path);
        let mut params = HashMap::new();
        let Some(handlers) = find_path(&self.root, &segments, 0, &mut params)? else {
            return Ok(RouteMatch::NotFound);
        };

        let view = if method == "HEAD" {
            handlers
                .methods
                .get("HEAD")
                .or_else(|| handlers.methods.get("GET"))
                .cloned()
        } else {
            handlers.methods.get(method).cloned()
        };

        if let Some(view) = view.or_else(|| handlers.any_method.clone()) {
            return Ok(match view {
                RegisteredHandler::Sync(view) => RouteMatch::View { view, params },
                RegisteredHandler::Async(view) => RouteMatch::AsyncView { view, params },
            });
        }

        let mut allowed: BTreeSet<String> = handlers.methods.keys().cloned().collect();
        if allowed.contains("GET") {
            allowed.insert("HEAD".to_string());
        }

        if allowed.is_empty() {
            Ok(RouteMatch::NotFound)
        } else {
            Ok(RouteMatch::MethodNotAllowed {
                allowed: allowed.into_iter().collect(),
                params,
            })
        }
    }

    fn insert_path(&mut self, path: &str) -> &mut RouteHandlers {
        let segments = route_segments(path);
        let mut node = &mut self.root;

        for (index, segment) in segments.iter().enumerate() {
            if let Some(name) = segment.strip_prefix(':') {
                assert!(
                    !name.is_empty(),
                    "route parameter names cannot be empty in `{path}`"
                );
                if node.parameter.is_none() {
                    node.parameter = Some(ParameterEdge {
                        name: name.to_string(),
                        node: Box::new(Node::new()),
                    });
                }
                let edge = node
                    .parameter
                    .as_mut()
                    .expect("parameter edge was inserted");
                assert_eq!(
                    edge.name, name,
                    "conflicting parameter names `{}` and `{name}` in route pattern `{path}`",
                    edge.name
                );
                node = &mut edge.node;
            } else if let Some(name) = segment.strip_prefix('*') {
                assert!(
                    index + 1 == segments.len(),
                    "catch-all route segment must be last in `{path}`"
                );
                assert!(
                    !name.is_empty(),
                    "catch-all parameter names cannot be empty in `{path}`"
                );
                if node.catch_all.is_none() {
                    node.catch_all = Some(ParameterEdge {
                        name: name.to_string(),
                        node: Box::new(Node::new()),
                    });
                }
                let edge = node
                    .catch_all
                    .as_mut()
                    .expect("catch-all edge was inserted");
                assert_eq!(
                    edge.name, name,
                    "conflicting catch-all names `{}` and `{name}` in route pattern `{path}`",
                    edge.name
                );
                node = &mut edge.node;
            } else {
                node = node
                    .static_children
                    .entry((*segment).to_string())
                    .or_insert_with(Node::new);
            }
        }

        &mut node.handlers
    }

    fn node_for_pattern(&self, path: &str) -> Option<&Node> {
        let segments = route_segments(path);
        let mut node = &self.root;

        for (index, segment) in segments.iter().enumerate() {
            if let Some(name) = segment.strip_prefix(':') {
                let edge = node.parameter.as_ref()?;
                if edge.name != name {
                    return None;
                }
                node = &edge.node;
            } else if let Some(name) = segment.strip_prefix('*') {
                if index + 1 != segments.len() {
                    return None;
                }
                let edge = node.catch_all.as_ref()?;
                if edge.name != name {
                    return None;
                }
                node = &edge.node;
            } else {
                node = node.static_children.get(*segment)?;
            }
        }

        Some(node)
    }
}

fn route_segments(path: &str) -> Vec<&str> {
    path.strip_prefix('/').unwrap_or(path).split('/').collect()
}

fn find_path<'a>(
    node: &'a Node,
    segments: &[&str],
    index: usize,
    params: &mut HashMap<String, String>,
) -> Result<Option<&'a RouteHandlers>, ()> {
    if index == segments.len() {
        return Ok((!node.handlers.is_empty()).then_some(&node.handlers));
    }

    let segment = segments[index];

    if let Some(child) = node.static_children.get(segment)
        && let Some(handlers) = find_path(child, segments, index + 1, params)?
    {
        return Ok(Some(handlers));
    }

    if let Some(edge) = &node.parameter {
        let value = decode_path_value(segment)?;
        params.insert(edge.name.clone(), value);
        if let Some(handlers) = find_path(&edge.node, segments, index + 1, params)? {
            return Ok(Some(handlers));
        }
        params.remove(&edge.name);
    }

    if let Some(edge) = &node.catch_all {
        let remaining = segments[index..].join("/");
        let value = decode_path_value(&remaining)?;
        params.insert(edge.name.clone(), value);
        if let Some(handlers) = find_path(&edge.node, segments, segments.len(), params)? {
            return Ok(Some(handlers));
        }
        params.remove(&edge.name);
    }

    Ok(None)
}

fn decode_path_value(value: &str) -> Result<String, ()> {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;

    while index < bytes.len() {
        if bytes[index] == b'%' {
            let high = *bytes.get(index + 1).ok_or(())?;
            let low = *bytes.get(index + 2).ok_or(())?;
            let high = crate::server::hex_value(high).ok_or(())?;
            let low = crate::server::hex_value(low).ok_or(())?;
            decoded.push((high << 4) | low);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }

    String::from_utf8(decoded).map_err(|_| ())
}

fn remove_path(node: &mut Node, segments: &[&str], index: usize) -> usize {
    if index == segments.len() {
        let removed = node.handlers.len();
        node.handlers = RouteHandlers::default();
        return removed;
    }

    let segment = segments[index];
    if let Some(name) = segment.strip_prefix(':') {
        let Some(edge) = node.parameter.as_mut() else {
            return 0;
        };
        if edge.name != name {
            return 0;
        }
        let (removed, edge_is_empty) = {
            let removed = remove_path(&mut edge.node, segments, index + 1);
            (removed, edge.node.is_empty())
        };
        if edge_is_empty {
            node.parameter = None;
        }
        return removed;
    } else if let Some(name) = segment.strip_prefix('*') {
        let Some(edge) = node.catch_all.as_mut() else {
            return 0;
        };
        if edge.name != name || index + 1 != segments.len() {
            return 0;
        }
        let (removed, edge_is_empty) = {
            let removed = remove_path(&mut edge.node, segments, index + 1);
            (removed, edge.node.is_empty())
        };
        if edge_is_empty {
            node.catch_all = None;
        }
        return removed;
    } else if let Some(child) = node.static_children.get_mut(segment) {
        let (removed, child_is_empty) = {
            let removed = remove_path(child, segments, index + 1);
            (removed, child.is_empty())
        };
        if child_is_empty {
            node.static_children.remove(segment);
        }
        return removed;
    }

    0
}

#[cfg(test)]
mod tests {
    use super::{RouteMatch, Router};
    use crate::server::{BlankReq, BlankRes};
    use std::sync::Arc;

    fn add_any(router: &mut Router, path: &str, view: fn(&BlankReq, &mut BlankRes)) {
        router.add_any(path, Arc::new(view));
    }

    fn static_view(_: &BlankReq, out: &mut BlankRes) {
        out.text("static");
    }

    fn parameter_view(_: &BlankReq, out: &mut BlankRes) {
        out.text("parameter");
    }

    fn catch_all_view(_: &BlankReq, out: &mut BlankRes) {
        out.text("catch-all");
    }

    #[test]
    fn static_routes_precede_parameters_and_catch_all() {
        let mut router = Router::default();
        add_any(&mut router, "/users/*rest", catch_all_view);
        add_any(&mut router, "/users/:id", parameter_view);
        add_any(&mut router, "/users/new", static_view);

        let RouteMatch::View { view, params } = router.resolve("/users/new", "GET").unwrap() else {
            panic!("static route should match");
        };
        let mut response = BlankRes::new();
        view(&BlankReq::default(), &mut response);
        assert_eq!(response.body(), b"static");
        assert!(params.is_empty());

        let RouteMatch::View { view, params } = router.resolve("/users/42", "GET").unwrap() else {
            panic!("parameter route should match");
        };
        let mut response = BlankRes::new();
        view(&BlankReq::default(), &mut response);
        assert_eq!(response.body(), b"parameter");
        assert_eq!(params.get("id").map(String::as_str), Some("42"));

        let RouteMatch::View { view, params } = router.resolve("/users/a/b", "GET").unwrap() else {
            panic!("catch-all route should match");
        };
        let mut response = BlankRes::new();
        view(&BlankReq::default(), &mut response);
        assert_eq!(response.body(), b"catch-all");
        assert_eq!(params.get("rest").map(String::as_str), Some("a/b"));
    }

    #[test]
    fn parameter_values_are_percent_decoded_without_plus_conversion() {
        let mut router = Router::default();
        add_any(&mut router, "/items/:value", parameter_view);

        let RouteMatch::View { params, .. } = router.resolve("/items/a%2Fb+z", "GET").unwrap()
        else {
            panic!("parameter route should match");
        };
        assert_eq!(params.get("value").map(String::as_str), Some("a/b+z"));
        assert!(router.resolve("/items/%GG", "GET").is_err());
    }

    #[test]
    #[should_panic(expected = "conflicting parameter names")]
    fn conflicting_parameter_names_fail_at_registration() {
        let mut router = Router::default();
        add_any(&mut router, "/users/:id", parameter_view);
        add_any(&mut router, "/users/:name", parameter_view);
    }

    #[test]
    fn removing_parameter_routes_prunes_their_conflicting_edges() {
        let mut router = Router::default();
        add_any(&mut router, "/users/:id", parameter_view);
        assert!(router.remove_path("/users/:id"));
        add_any(&mut router, "/users/:name", parameter_view);
        assert_eq!(router.route_count(), 1);
    }
}
