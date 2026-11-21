//! Debug rendering of the syntax tree, e.g.
//!
//! ```text
//! assign `=`
//! ├─ target: ident `x`
//! ╰─ value: binary `+`
//!    ├─ lhs: num 1
//!    ╰─ rhs: num 2
//! ```

use std::fmt;

use super::{Ast, Block, Expr, ExprKind, Stmt, StmtKind};

pub(super) struct AstTree<'a>(pub &'a Ast);

impl fmt::Display for AstTree<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for stmt in &self.0.stmts {
            let node = Node::stmt(stmt);
            writeln!(f, "{}", node.label)?;
            node.write_children(f, "")?;
        }
        Ok(())
    }
}

struct Node {
    label: String,
    children: Vec<Node>,
}

impl Node {
    fn new(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            children: Vec::new(),
        }
    }

    fn child(mut self, child: Node) -> Self {
        self.children.push(child);
        self
    }

    /// Prefixes the label with the role the node plays in its parent.
    fn role(mut self, role: impl fmt::Display) -> Self {
        self.label = format!("{role}: {}", self.label);
        self
    }

    fn write_children(&self, f: &mut fmt::Formatter<'_>, prefix: &str) -> fmt::Result {
        let Some(last) = self.children.len().checked_sub(1) else {
            return Ok(());
        };
        for (i, child) in self.children.iter().enumerate() {
            let (edge, indent) = if i == last {
                ("╰─", "   ")
            } else {
                ("├─", "│  ")
            };
            writeln!(f, "{prefix}{edge} {}", child.label)?;
            child.write_children(f, &format!("{prefix}{indent}"))?;
        }
        Ok(())
    }

    fn stmt(stmt: &Stmt) -> Self {
        match &stmt.kind {
            StmtKind::Expr(expr) => Node::new("expr").child(Node::expr(expr)),
            StmtKind::Assign { target, op, value } => Node::new(format!("assign `{}`", op.node))
                .child(Node::expr(target).role("target"))
                .child(Node::expr(value).role("value")),
            StmtKind::Block(block) => Node::block(block),
            StmtKind::If {
                branches,
                else_branch,
            } => {
                let mut node = Node::new("if");
                for (i, branch) in branches.iter().enumerate() {
                    node = node.child(
                        Node::new(if i == 0 { "if" } else { "elif" })
                            .child(Node::expr(&branch.condition).role("condition"))
                            .child(Node::block(&branch.body).role("body")),
                    );
                }
                match else_branch {
                    Some(block) => node.child(Node::block(block).role("else")),
                    None => node,
                }
            }
            StmtKind::For {
                var,
                iterable,
                body,
            } => Node::new(format!("for `{}`", var.name))
                .child(Node::expr(iterable).role("in"))
                .child(Node::block(body).role("body")),
        }
    }

    fn block(block: &Block) -> Self {
        Node {
            label: "block".into(),
            children: block.stmts.iter().map(Node::stmt).collect(),
        }
    }

    fn expr(expr: &Expr) -> Self {
        match &expr.kind {
            ExprKind::Nil => Node::new("nil"),
            ExprKind::Num(n) => Node::new(format!("num {n}")),
            ExprKind::Bool(b) => Node::new(format!("bool {b}")),
            ExprKind::Str(s) => Node::new(format!("str {s:?}")),
            ExprKind::Ident(name) => Node::new(format!("ident `{name}`")),
            ExprKind::Array(elements) => Node {
                label: "array".into(),
                children: elements
                    .iter()
                    .enumerate()
                    .map(|(i, e)| Node::expr(e).role(format_args!("[{i}]")))
                    .collect(),
            },
            ExprKind::Dict(entries) => Node {
                label: "dict".into(),
                children: entries
                    .iter()
                    .map(|e| Node::expr(&e.value).role(format_args!("{:?}", e.key.node)))
                    .collect(),
            },
            ExprKind::Unary { op, operand } => {
                Node::new(format!("unary `{}`", op.node)).child(Node::expr(operand))
            }
            ExprKind::Binary { op, lhs, rhs } => Node::new(format!("binary `{}`", op.node))
                .child(Node::expr(lhs).role("lhs"))
                .child(Node::expr(rhs).role("rhs")),
            ExprKind::Call { callee, args } => {
                let mut node = Node::new("call").child(Node::expr(callee).role("callee"));
                for (i, arg) in args.iter().enumerate() {
                    let child = Node::expr(&arg.value);
                    node = node.child(match &arg.keyword {
                        Some(keyword) => child.role(format_args!("arg {}", keyword.name)),
                        None => child.role(format_args!("arg {i}")),
                    });
                }
                node
            }
            ExprKind::Index { target, index } => Node::new("index")
                .child(Node::expr(target).role("target"))
                .child(Node::expr(index).role("index")),
            ExprKind::Property { target, name } => Node::new(format!("property `{}`", name.name))
                .child(Node::expr(target).role("target")),
        }
    }
}
