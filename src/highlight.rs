// Which Prism grammar, if any, colours a text preview. The browser does the
// colouring (static/highlight.js); the server only names the grammar, so a
// page without one never loads the highlighter.

// Tokenizing runs on the visitor's main thread, so only files this small are
// coloured: a bigger one would stall a phone.
pub const MAX_BYTES: usize = 100 * 1024;

// Each grammar in static/prism.js with the file names it colours: `*.ext` for
// an extension, `name.*` for a prefix, or a whole name, all lowercase.
const LANGUAGES: &[(&str, &[&str])] = &[
    (
        "bash",
        &[
            "*.sh",
            "*.bash",
            "*.zsh",
            ".bashrc",
            ".bash_profile",
            ".zshrc",
            ".profile",
        ],
    ),
    ("c", &["*.c", "*.h"]),
    ("cpp", &["*.cc", "*.cpp", "*.cxx", "*.hh", "*.hpp", "*.hxx"]),
    ("csharp", &["*.cs"]),
    ("css", &["*.css"]),
    ("diff", &["*.diff", "*.patch"]),
    (
        "docker",
        &[
            "dockerfile",
            "containerfile",
            "dockerfile.*",
            "*.dockerfile",
        ],
    ),
    ("go", &["*.go"]),
    ("ini", &["*.ini", "*.cfg", ".editorconfig", ".gitconfig"]),
    ("java", &["*.java"]),
    ("javascript", &["*.js", "*.mjs", "*.cjs"]),
    ("json", &["*.json", "*.geojson", "*.webmanifest"]),
    ("jsx", &["*.jsx"]),
    ("log", &["*.log"]),
    ("makefile", &["makefile", "gnumakefile", "*.mk", "*.mak"]),
    ("markdown", &["*.md", "*.markdown"]),
    ("markup", &["*.html", "*.htm", "*.xhtml", "*.xml", "*.svg"]),
    ("python", &["*.py", "*.pyi"]),
    ("rust", &["*.rs"]),
    ("sql", &["*.sql"]),
    ("toml", &["*.toml", "cargo.lock"]),
    ("tsx", &["*.tsx"]),
    ("typescript", &["*.ts", "*.mts", "*.cts"]),
    ("yaml", &["*.yaml", "*.yml"]),
];

pub fn language_for(filename: &str) -> Option<&'static str> {
    let name = filename.to_ascii_lowercase();
    LANGUAGES
        .iter()
        .find(|(_, patterns)| patterns.iter().any(|pattern| name_matches(&name, pattern)))
        .map(|(language, _)| *language)
}

// The `*` stands for at least one character, so `.rs` alone is no Rust file.
fn name_matches(name: &str, pattern: &str) -> bool {
    if let Some(suffix) = pattern.strip_prefix('*') {
        name.len() > suffix.len() && name.ends_with(suffix)
    } else if let Some(prefix) = pattern.strip_suffix('*') {
        name.len() > prefix.len() && name.starts_with(prefix)
    } else {
        name == pattern
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extensions_pick_their_grammar_in_any_case() {
        let cases = [
            ("main.rs", "rust"),
            ("MAIN.RS", "rust"),
            ("app.py", "python"),
            ("stubs.pyi", "python"),
            ("app.js", "javascript"),
            ("app.test.mjs", "javascript"),
            ("config.cjs", "javascript"),
            ("index.ts", "typescript"),
            ("types.d.ts", "typescript"),
            ("Button.tsx", "tsx"),
            ("Button.jsx", "jsx"),
            ("package.json", "json"),
            ("site.webmanifest", "json"),
            ("main.go", "go"),
            ("Main.java", "java"),
            ("lib.c", "c"),
            ("lib.h", "c"),
            ("lib.cpp", "cpp"),
            ("lib.hpp", "cpp"),
            ("Program.cs", "csharp"),
            ("deploy.sh", "bash"),
            ("compose.yml", "yaml"),
            ("compose.yaml", "yaml"),
            ("Cargo.toml", "toml"),
            ("setup.cfg", "ini"),
            ("php.ini", "ini"),
            ("schema.sql", "sql"),
            ("index.html", "markup"),
            ("feed.xml", "markup"),
            ("icon.svg", "markup"),
            ("app.css", "css"),
            ("README.md", "markdown"),
            ("fix.patch", "diff"),
            ("changes.diff", "diff"),
            ("server.log", "log"),
        ];
        for (name, language) in cases {
            assert_eq!(language_for(name), Some(language), "{name}");
        }
    }

    #[test]
    fn well_known_names_pick_their_grammar() {
        let cases = [
            ("Dockerfile", "docker"),
            ("dockerfile", "docker"),
            ("Dockerfile.dev", "docker"),
            ("Containerfile", "docker"),
            ("web.dockerfile", "docker"),
            ("Makefile", "makefile"),
            ("GNUmakefile", "makefile"),
            ("rules.mk", "makefile"),
            (".bashrc", "bash"),
            (".zshrc", "bash"),
            (".gitconfig", "ini"),
            (".editorconfig", "ini"),
            ("Cargo.lock", "toml"),
        ];
        for (name, language) in cases {
            assert_eq!(language_for(name), Some(language), "{name}");
        }
    }

    #[test]
    fn other_names_get_no_grammar() {
        for name in [
            "notes.txt",
            "data.csv",
            "README",
            "LICENSE",
            "archive.tar.gz",
            "photo.png",
            "noextension",
            "",
            ".rs",
            "rs",
            "main.rs.bak",
            "Makefile.bak",
            "dockerfile-notes.txt",
            "Dockerfile.",
        ] {
            assert_eq!(language_for(name), None, "{name:?}");
        }
    }
}
