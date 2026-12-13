//! Filesystem-tool bundle — read, write, edit, and read-only search.

use crate::extension::instance::{ExtensionInstance, InstantiateFuture, ScopeCtx};
use crate::extension::manifest::ExtensionManifest;
use crate::extension::{Extension, ExtensionRef, HookKind};
use crate::tools::{EditFile, Glob, Grep, ReadFile, WriteFile};
use std::sync::Arc;

pub struct FsExtension;

impl Extension for FsExtension {
    fn name(&self) -> &'static str {
        "fs"
    }

    fn supported_hooks(&self) -> &[HookKind] {
        &[HookKind::Tool]
    }

    fn manifest(&self) -> ExtensionManifest {
        ExtensionManifest {
            name: self.name().to_string(),
            extension_ref: ExtensionRef::builtin(self.name()),
            supported_hooks: vec![HookKind::Tool],
            required_capabilities: Vec::new(),
            requested_capabilities: Vec::new(),
            provides_capabilities: Vec::new(),
        }
    }

    fn instantiate<'a>(&'a self, _scope_ctx: ScopeCtx<'a>) -> InstantiateFuture<'a> {
        let manifest = self.manifest();
        Box::pin(async move { Ok(Arc::new(FsInstance { manifest }) as Arc<dyn ExtensionInstance>) })
    }
}

struct FsInstance {
    manifest: ExtensionManifest,
}

impl ExtensionInstance for FsInstance {
    fn manifest(&self) -> &ExtensionManifest {
        &self.manifest
    }

    fn tools(&self) -> Vec<Arc<dyn crate::tool::Tool>> {
        vec![
            Arc::new(ReadFile),
            Arc::new(WriteFile),
            Arc::new(EditFile),
            Arc::new(Glob),
            Arc::new(Grep),
        ]
    }
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::*;
    use crate::grants::{Allowlist, FsGrant, ShellGrant};
    use crate::test_support::{fresh_session, tool_context};
    use crate::tool::{Tool, ToolRegistry};
    use serde_json::json;
    use std::{fs, os::unix::fs::symlink};

    #[tokio::test]
    async fn fs_search_respects_grants_ignores_and_binary_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let work = root.join("work");
        let outside = root.join("work-other");
        for dir in [
            work.join("nested"),
            work.join("excluded"),
            work.join("linked-ignore"),
            outside.clone(),
        ] {
            fs::create_dir_all(dir).unwrap();
        }
        // A search must not consult this rule above its allowed read root.
        fs::write(root.join(".gitignore"), "work/\n").unwrap();
        fs::write(
            work.join(".gitignore"),
            "*.tmp\nexcluded/\nnested/parent-rule.txt\n",
        )
        .unwrap();
        fs::write(
            work.join("nested/.gitignore"),
            "!keep.tmp\nlocal-rule.txt\n",
        )
        .unwrap();
        fs::write(outside.join(".gitignore"), "*.txt\n").unwrap();
        symlink(
            outside.join(".gitignore"),
            work.join("linked-ignore/.gitignore"),
        )
        .unwrap();
        for name in [
            "z.txt",
            "a.txt",
            "skip.tmp",
            "excluded/hidden.txt",
            "nested/keep.tmp",
            "nested/parent-rule.txt",
            "nested/local-rule.txt",
            "linked-ignore/visible.txt",
        ] {
            fs::write(work.join(name), "before\nA.b\naXb\nafter\n").unwrap();
        }
        fs::write(work.join("binary.txt"), b"A.b\n\0").unwrap();
        fs::write(work.join("not-utf8.txt"), b"A.b\n\xff").unwrap();
        fs::write(outside.join("private.txt"), "A.b\n").unwrap();
        symlink(&outside, work.join("alias")).unwrap();
        symlink(outside.join("private.txt"), work.join("alias.txt")).unwrap();
        let (_, session) = fresh_session().await;
        let mut ctx = tool_context(session, Arc::new(ToolRegistry::new()));
        ctx.grants.fs = Some(FsGrant {
            allow_read: Allowlist::Only(vec![work.to_str().unwrap().into()]),
            allow_write: Allowlist::Only(vec![]),
        });
        ctx.grants.shell = Some(ShellGrant {
            allow: Allowlist::Only(vec![]),
            ..Default::default()
        });
        let tools = FsInstance {
            manifest: FsExtension.manifest(),
        }
        .tools();
        let find = |name| {
            tools
                .iter()
                .find(|tool| tool.descriptor().name == name)
                .unwrap()
        };
        let glob = find("glob");
        let grep = find("grep");
        let args = json!({"path": work, "pattern": "**/*.{txt,tmp}", "max_results": 2});
        assert_eq!(
            glob.execute(args.clone(), &ctx).await.unwrap(),
            "\"a.txt\"\n\"binary.txt\"\n[truncated; continue with offset=3]"
        );
        let mut page = args;
        page["offset"] = json!(3);
        page["max_results"] = json!(100);
        assert_eq!(
            glob.execute(page, &ctx).await.unwrap(),
            "\"linked-ignore/visible.txt\"\n\"nested/keep.tmp\"\n\"not-utf8.txt\"\n\"z.txt\""
        );
        let matches = grep.execute(json!({"path": work, "pattern": "a.b", "literal": true, "ignore_case": true, "glob": "*.txt", "context": 1}), &ctx).await.unwrap();
        assert_eq!(
            matches,
            "\"a.txt\":2\n1-before\n2:A.b\n3-aXb\n\"z.txt\":2\n1-before\n2:A.b\n3-aXb"
        );
        assert_eq!(
            grep.execute(
                json!({"path": work.join("a.txt"), "pattern": "^a.b$"}),
                &ctx
            )
            .await
            .unwrap(),
            "\"a.txt\":3\n3:aXb"
        );
        assert_eq!(
            glob.execute(
                json!({"path": work.join("nested"), "pattern": "*.txt"}),
                &ctx
            )
            .await
            .unwrap(),
            "[no results]"
        );
        for path in [
            outside,
            work.join("../work-other"),
            work.join("alias"),
            work.join("alias/private.txt"),
            work.join("alias.txt"),
        ] {
            assert!(
                grep.execute(json!({"path": path, "pattern": "A.b"}), &ctx)
                    .await
                    .is_err(),
                "{}",
                path.display()
            );
        }
        ctx.grants.fs.as_mut().unwrap().allow_read = Allowlist::Only(vec![]);
        assert!(
            Glob.execute(json!({"path": work, "pattern": "**"}), &ctx)
                .await
                .is_err()
        );
    }
}
