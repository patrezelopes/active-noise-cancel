# Regras de commits e PRs

- O autor dos commits é sempre o usuário (a identidade do `git config`). **Nunca** use o Claude, a
  Anthropic ou qualquer agente como autor (`--author`) ou committer.
- **Nunca** adicione `Co-Authored-By`, "Generated with Claude Code", links de sessão ou qualquer outra
  linha de atribuição a IA em mensagens de commit, descrições de PR, tags ou release notes. Isso vale
  também para subagents e para commits feitos em worktrees.
- Mensagens em português, no imperativo ou descritivas, explicando o porquê quando não for óbvio.
- Antes de enviar (push), confira: `git log --format='%an <%ae>%n%B' | grep -i -E "co-authored|claude|anthropic"`
  não pode encontrar atribuição (o nome do arquivo `CLAUDE.md` é a única exceção aceitável).
- Commit e push só quando o usuário pedir.
