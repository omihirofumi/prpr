# A program cannot change the directory of the shell that started it, so prpr names the review
# workspace in a file and this function, running in the shell itself, moves there.
prpr() {
  local file code directory
  file="$(command mktemp "${TMPDIR:-/tmp}/prpr-cwd.XXXXXX")" || {
    command prpr "$@"
    return
  }
  command prpr --cwd-file "$file" "$@"
  code=$?
  directory="$(<"$file")"
  command rm -f -- "$file"
  if [[ -n "$directory" ]]; then
    builtin cd -- "$directory"
  fi
  return $code
}
