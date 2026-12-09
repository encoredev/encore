//! A flat [`Ast`] as the [`goast`] tree it stands for.
//!
//! The prototype's oracle: a flat parse converted here must equal
//! [`crate::goparser`]'s parse of the same source, positions and all. It is
//! also the bridge a migration could use, converting for consumers not yet
//! ported (at the cost of building the boxed tree).

use super::*;
use crate::goast;

/// The [`goast::GoFile`] an [`Ast`] stands for.
pub fn to_goast(ast: &Ast) -> goast::GoFile {
    let c = Converter { ast };
    let f = &ast.file;
    goast::GoFile {
        doc: c.group_opt(f.doc),
        package: f.package,
        name: c.ident(f.name),
        decls: ast.list(f.decls).iter().map(|&d| c.decl(d)).collect(),
        file_start: f.file_start,
        file_end: f.file_end,
        imports: ast
            .list(f.imports)
            .iter()
            .map(|&s| match c.spec(s) {
                goast::Spec::Import(spec) => spec,
                _ => unreachable!("imports are import specs"),
            })
            .collect(),
        go_version: f.go_version.clone(),
        comments: ast.list(f.comments).iter().map(|&g| c.group(g)).collect(),
    }
}

struct Converter<'a> {
    ast: &'a Ast,
}

impl Converter<'_> {
    fn text(&self, t: Text) -> String {
        self.ast.str(t).to_string()
    }

    fn ident(&self, id: Ident) -> goast::Ident {
        goast::Ident {
            name_pos: id.name_pos,
            name: self.text(id.name),
        }
    }

    fn idents(&self, list: List<Ident>) -> Vec<goast::Ident> {
        self.ast.list(list).iter().map(|&i| self.ident(i)).collect()
    }

    fn basic_lit(&self, lit: BasicLit) -> goast::BasicLit {
        goast::BasicLit {
            value_pos: lit.value_pos,
            value_end: lit.value_end,
            kind: lit.kind,
            value: self.text(lit.value),
        }
    }

    fn group(&self, id: CommentGroupId) -> goast::CommentGroup {
        goast::CommentGroup {
            list: self
                .ast
                .list(self.ast.comment_group(id).list)
                .iter()
                .map(|c| goast::Comment {
                    slash: c.slash,
                    text: self.text(c.text),
                })
                .collect(),
        }
    }

    fn group_opt(&self, id: Option<CommentGroupId>) -> Option<goast::CommentGroup> {
        id.map(|g| self.group(g))
    }

    fn boxed(&self, id: ExprId) -> Box<goast::Expr> {
        Box::new(self.expr(id))
    }

    fn boxed_opt(&self, id: Option<ExprId>) -> Option<Box<goast::Expr>> {
        id.map(|e| self.boxed(e))
    }

    fn exprs(&self, list: List<ExprId>) -> Vec<goast::Expr> {
        self.ast.list(list).iter().map(|&e| self.expr(e)).collect()
    }

    fn func_type(&self, t: &FuncType) -> goast::FuncType {
        goast::FuncType {
            func: t.func,
            type_params: t.type_params.map(|f| self.field_list(f)),
            params: t.params.map(|f| self.field_list(f)),
            results: t.results.map(|f| self.field_list(f)),
        }
    }

    fn call(&self, c: &CallExpr) -> goast::CallExpr {
        goast::CallExpr {
            fun: self.boxed(c.fun),
            lparen: c.lparen,
            args: self.exprs(c.args),
            ellipsis: c.ellipsis,
            rparen: c.rparen,
        }
    }

    fn expr(&self, id: ExprId) -> goast::Expr {
        use goast::Expr as G;
        match *self.ast.expr(id) {
            Expr::Bad(BadExpr { from, to }) => G::Bad(goast::BadExpr { from, to }),
            Expr::Ident(i) => G::Ident(self.ident(i)),
            Expr::Ellipsis(Ellipsis { ellipsis, elt }) => G::Ellipsis(goast::Ellipsis {
                ellipsis,
                elt: self.boxed_opt(elt),
            }),
            Expr::BasicLit(lit) => G::BasicLit(self.basic_lit(lit)),
            Expr::FuncLit(FuncLit { typ, body }) => G::FuncLit(goast::FuncLit {
                typ: self.func_type(&typ),
                body: self.block(body),
            }),
            Expr::CompositeLit(CompositeLit {
                typ,
                lbrace,
                elts,
                rbrace,
                incomplete,
            }) => G::CompositeLit(goast::CompositeLit {
                typ: self.boxed_opt(typ),
                lbrace,
                elts: self.exprs(elts),
                rbrace,
                incomplete,
            }),
            Expr::Paren(ParenExpr { lparen, x, rparen }) => G::Paren(goast::ParenExpr {
                lparen,
                x: self.boxed(x),
                rparen,
            }),
            Expr::Selector(SelectorExpr { x, sel }) => G::Selector(goast::SelectorExpr {
                x: self.boxed(x),
                sel: self.ident(sel),
            }),
            Expr::Index(IndexExpr {
                x,
                lbrack,
                index,
                rbrack,
            }) => G::Index(goast::IndexExpr {
                x: self.boxed(x),
                lbrack,
                index: self.boxed(index),
                rbrack,
            }),
            Expr::IndexList(IndexListExpr {
                x,
                lbrack,
                indices,
                rbrack,
            }) => G::IndexList(goast::IndexListExpr {
                x: self.boxed(x),
                lbrack,
                indices: self.exprs(indices),
                rbrack,
            }),
            Expr::Slice(SliceExpr {
                x,
                lbrack,
                low,
                high,
                max,
                slice3,
                rbrack,
            }) => G::Slice(goast::SliceExpr {
                x: self.boxed(x),
                lbrack,
                low: self.boxed_opt(low),
                high: self.boxed_opt(high),
                max: self.boxed_opt(max),
                slice3,
                rbrack,
            }),
            Expr::TypeAssert(TypeAssertExpr {
                x,
                lparen,
                typ,
                rparen,
            }) => G::TypeAssert(goast::TypeAssertExpr {
                x: self.boxed(x),
                lparen,
                typ: self.boxed_opt(typ),
                rparen,
            }),
            Expr::Call(c) => G::Call(self.call(&c)),
            Expr::Star(StarExpr { star, x }) => G::Star(goast::StarExpr {
                star,
                x: self.boxed(x),
            }),
            Expr::Unary(UnaryExpr { op_pos, op, x }) => G::Unary(goast::UnaryExpr {
                op_pos,
                op,
                x: self.boxed(x),
            }),
            Expr::Binary(BinaryExpr { x, op_pos, op, y }) => G::Binary(goast::BinaryExpr {
                x: self.boxed(x),
                op_pos,
                op,
                y: self.boxed(y),
            }),
            Expr::KeyValue(KeyValueExpr { key, colon, value }) => {
                G::KeyValue(goast::KeyValueExpr {
                    key: self.boxed(key),
                    colon,
                    value: self.boxed(value),
                })
            }
            Expr::Array(ArrayType { lbrack, len, elt }) => G::Array(goast::ArrayType {
                lbrack,
                len: self.boxed_opt(len),
                elt: self.boxed(elt),
            }),
            Expr::Struct(StructType {
                struct_pos,
                fields,
                incomplete,
            }) => G::Struct(goast::StructType {
                struct_pos,
                fields: self.field_list(fields),
                incomplete,
            }),
            Expr::Func(t) => G::Func(self.func_type(&t)),
            Expr::Interface(InterfaceType {
                interface,
                methods,
                incomplete,
            }) => G::Interface(goast::InterfaceType {
                interface,
                methods: self.field_list(methods),
                incomplete,
            }),
            Expr::Map(MapType { map, key, value }) => G::Map(goast::MapType {
                map,
                key: self.boxed(key),
                value: self.boxed(value),
            }),
            Expr::Chan(ChanType {
                begin,
                arrow,
                dir,
                value,
            }) => G::Chan(goast::ChanType {
                begin,
                arrow,
                dir,
                value: self.boxed(value),
            }),
        }
    }

    fn field(&self, id: FieldId) -> goast::Field {
        let f = self.ast.field(id);
        goast::Field {
            doc: self.group_opt(f.doc),
            names: self.idents(f.names),
            typ: f.typ.map(|t| self.expr(t)),
            tag: f.tag.map(|t| self.basic_lit(t)),
            comment: self.group_opt(f.comment),
        }
    }

    fn field_list(&self, id: FieldListId) -> goast::FieldList {
        let fl = self.ast.field_list(id);
        goast::FieldList {
            opening: fl.opening,
            list: self
                .ast
                .list(fl.list)
                .iter()
                .map(|&f| self.field(f))
                .collect(),
            closing: fl.closing,
        }
    }

    fn block(&self, id: BlockId) -> goast::BlockStmt {
        let b = self.ast.block(id);
        goast::BlockStmt {
            lbrace: b.lbrace,
            list: self.stmts(b.list),
            rbrace: b.rbrace,
        }
    }

    fn stmts(&self, list: List<StmtId>) -> Vec<goast::Stmt> {
        self.ast.list(list).iter().map(|&s| self.stmt(s)).collect()
    }

    fn stmt_opt(&self, id: Option<StmtId>) -> Option<goast::Stmt> {
        id.map(|s| self.stmt(s))
    }

    fn call_of(&self, id: ExprId) -> goast::CallExpr {
        match self.ast.expr(id) {
            Expr::Call(c) => self.call(c),
            _ => unreachable!("go/defer holds a call"),
        }
    }

    fn stmt(&self, id: StmtId) -> goast::Stmt {
        use goast::Stmt as G;
        match *self.ast.stmt(id) {
            Stmt::Bad(BadStmt { from, to }) => G::Bad(goast::BadStmt { from, to }),
            Stmt::Decl(d) => G::Decl(goast::DeclStmt {
                decl: Box::new(self.decl(d.decl)),
            }),
            Stmt::Empty(EmptyStmt {
                semicolon,
                implicit,
            }) => G::Empty(goast::EmptyStmt {
                semicolon,
                implicit,
            }),
            Stmt::Labeled(LabeledStmt { label, colon, stmt }) => {
                G::Labeled(Box::new(goast::LabeledStmt {
                    label: self.ident(label),
                    colon,
                    stmt: self.stmt(stmt),
                }))
            }
            Stmt::Expr(s) => G::Expr(goast::ExprStmt { x: self.boxed(s.x) }),
            Stmt::Send(SendStmt { chan, arrow, value }) => G::Send(goast::SendStmt {
                chan: self.boxed(chan),
                arrow,
                value: self.boxed(value),
            }),
            Stmt::IncDec(IncDecStmt { x, tok_pos, tok }) => G::IncDec(goast::IncDecStmt {
                x: self.boxed(x),
                tok_pos,
                tok,
            }),
            Stmt::Assign(AssignStmt {
                lhs,
                tok_pos,
                tok,
                rhs,
            }) => G::Assign(goast::AssignStmt {
                lhs: self.exprs(lhs),
                tok_pos,
                tok,
                rhs: self.exprs(rhs),
            }),
            Stmt::Go(s) => G::Go(goast::GoStmt {
                go: s.go,
                call: self.call_of(s.call),
            }),
            Stmt::Defer(s) => G::Defer(goast::DeferStmt {
                defer: s.defer,
                call: self.call_of(s.call),
            }),
            Stmt::Return(ReturnStmt {
                return_pos,
                results,
            }) => G::Return(goast::ReturnStmt {
                return_pos,
                results: self.exprs(results),
            }),
            Stmt::Branch(BranchStmt {
                tok_pos,
                tok,
                label,
            }) => G::Branch(goast::BranchStmt {
                tok_pos,
                tok,
                label: label.map(|l| self.ident(l)),
            }),
            Stmt::Block(b) => G::Block(self.block(b)),
            Stmt::If(IfStmt {
                if_pos,
                init,
                cond,
                body,
                els,
            }) => G::If(Box::new(goast::IfStmt {
                if_pos,
                init: self.stmt_opt(init),
                cond: self.boxed(cond),
                body: self.block(body),
                els: self.stmt_opt(els),
            })),
            Stmt::CaseClause(CaseClause {
                case,
                list,
                colon,
                body,
            }) => G::CaseClause(goast::CaseClause {
                case,
                list: self.exprs(list),
                colon,
                body: self.stmts(body),
            }),
            Stmt::Switch(SwitchStmt {
                switch,
                init,
                tag,
                body,
            }) => G::Switch(Box::new(goast::SwitchStmt {
                switch,
                init: self.stmt_opt(init),
                tag: self.boxed_opt(tag),
                body: self.block(body),
            })),
            Stmt::TypeSwitch(TypeSwitchStmt {
                switch,
                init,
                assign,
                body,
            }) => G::TypeSwitch(Box::new(goast::TypeSwitchStmt {
                switch,
                init: self.stmt_opt(init),
                assign: self.stmt(assign),
                body: self.block(body),
            })),
            Stmt::CommClause(CommClause {
                case,
                comm,
                colon,
                body,
            }) => G::CommClause(Box::new(goast::CommClause {
                case,
                comm: self.stmt_opt(comm),
                colon,
                body: self.stmts(body),
            })),
            Stmt::Select(SelectStmt { select, body }) => G::Select(goast::SelectStmt {
                select,
                body: self.block(body),
            }),
            Stmt::For(ForStmt {
                for_pos,
                init,
                cond,
                post,
                body,
            }) => G::For(Box::new(goast::ForStmt {
                for_pos,
                init: self.stmt_opt(init),
                cond: self.boxed_opt(cond),
                post: self.stmt_opt(post),
                body: self.block(body),
            })),
            Stmt::Range(RangeStmt {
                for_pos,
                key,
                value,
                tok_pos,
                tok,
                range,
                x,
                body,
            }) => G::Range(Box::new(goast::RangeStmt {
                for_pos,
                key: self.boxed_opt(key),
                value: self.boxed_opt(value),
                tok_pos,
                tok,
                range,
                x: self.boxed(x),
                body: self.block(body),
            })),
        }
    }

    fn decl(&self, id: DeclId) -> goast::Decl {
        match *self.ast.decl(id) {
            Decl::Bad(BadDecl { from, to }) => goast::Decl::Bad(goast::BadDecl { from, to }),
            Decl::Gen(GenDecl {
                doc,
                tok_pos,
                tok,
                lparen,
                specs,
                rparen,
            }) => goast::Decl::Gen(goast::GenDecl {
                doc: self.group_opt(doc),
                tok_pos,
                tok,
                lparen,
                specs: self.ast.list(specs).iter().map(|&s| self.spec(s)).collect(),
                rparen,
            }),
            Decl::Func(FuncDecl {
                doc,
                recv,
                name,
                typ,
                body,
            }) => goast::Decl::Func(goast::FuncDecl {
                doc: self.group_opt(doc),
                recv: recv.map(|r| self.field_list(r)),
                name: self.ident(name),
                typ: self.func_type(&typ),
                body: body.map(|b| self.block(b)),
            }),
        }
    }

    fn spec(&self, id: SpecId) -> goast::Spec {
        match *self.ast.spec(id) {
            Spec::Import(ImportSpec {
                doc,
                name,
                path,
                comment,
                end_pos,
            }) => goast::Spec::Import(goast::ImportSpec {
                doc: self.group_opt(doc),
                name: name.map(|n| self.ident(n)),
                path: self.basic_lit(path),
                comment: self.group_opt(comment),
                end_pos,
            }),
            Spec::Value(ValueSpec {
                doc,
                names,
                typ,
                values,
                comment,
            }) => goast::Spec::Value(goast::ValueSpec {
                doc: self.group_opt(doc),
                names: self.idents(names),
                typ: self.boxed_opt(typ),
                values: self.exprs(values),
                comment: self.group_opt(comment),
            }),
            Spec::Type(TypeSpec {
                doc,
                name,
                type_params,
                assign,
                typ,
                comment,
            }) => goast::Spec::Type(goast::TypeSpec {
                doc: self.group_opt(doc),
                name: self.ident(name),
                type_params: type_params.map(|f| self.field_list(f)),
                assign,
                typ: self.boxed_opt(typ),
                comment: self.group_opt(comment),
            }),
        }
    }
}
