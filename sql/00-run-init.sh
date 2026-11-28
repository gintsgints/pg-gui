#!/bin/bash
# Runs the seed scripts laid out under sql/: one folder per database, one
# folder per schema inside it, a folder per object type inside that, one file
# per object, named
# <V|R>.<reserved>.<object_order>.<dependency_order>.<n>__<name>.sql — V for
# things created once, R for things that are safe to re-apply. Files in
# <database>/<schema>/upgrade/ are named V.<YYYY>.<MM>.<DD>.<HH>.<MI>__<name>.sql
# instead, so branches never claim the same number; they still sort in run
# order, across schemas too. Cluster-wide objects such as roles sit in type
# folders at the top level, with no database above them; database-wide ones
# may sit in type folders directly under the database, with no schema above
# them.
#
# The postgres entrypoint globs /docker-entrypoint-initdb.d/* and ignores
# directories, so this script is the single entry point it does see; it walks
# the folders itself: the cluster-wide folders first, then each database in
# turn — created first unless it is $POSTGRES_DB, which the entrypoint has
# already made — one object type at a time across every schema, in dependency
# order.

set -euo pipefail

init_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

# Dependency order, not alphabetical: extensions first, then the roles and
# schemas everything else is owned by, the types and tables the data is loaded
# into, the routines and views over those tables, and finally the privileges.
# A folder's position here is the `<object_order>` field of its V scripts'
# names; keep the two in step when adding one. Missing folders are skipped, so
# a folder only has to exist once it holds a file.
folders=(
    extensions  # 01
    roles       # 02
    schemas     # 03
    types       # 04
    sequences   # 05
    tables      # 06
    functions   # 07
    views       # 08
    matviews    # 09
    constraints # 10
    triggers    # 11
    upgrade     # 12
    indexes     # 13
    refresh     # 14
    grants      # 15
)

# Top-level folders that are neither a database nor cluster-wide objects.
not_run=(examples)

psql_on() {
    psql -v ON_ERROR_STOP=1 --username "$POSTGRES_USER" --dbname "$1" \
        --no-password --no-psqlrc "${@:2}"
}

# Whether $1 is one of the remaining arguments.
contains() {
    local item
    for item in "${@:2}"; do
        [ "$item" = "$1" ] && return 0
    done
    return 1
}

# Basename, then the path, NUL-separated — what the per-type sort keys on.
by_name() {
    local file
    for file in "$@"; do
        printf '%s\t%s\0' "${file##*/}" "$file"
    done
}

# run_folders <database> <dir>...: every object type in dependency order,
# gathering `<dir>/<type>/` across all the given dirs.
run_folders() {
    local database=$1 folder pattern dir file
    local -a files
    shift
    for folder in "${folders[@]}"; do
        # Versioned scripts before repeatable ones, each group in name order
        # across every dir's type folder (LC_ALL=C so the sort is the same
        # everywhere): the name's dependency_order, not the schema, decides
        # when one schema's table must exist before another's.
        for pattern in 'V*.sql' 'R*.sql'; do
            files=()
            for dir in "$@"; do
                files+=("$dir/$folder"/$pattern)
            done
            [ "${#files[@]}" -gt 0 ] || continue
            while IFS=$'\t' read -r -d '' _ file; do
                printf '%s: running %s on %s\n' "$0" "${file#"$init_dir"/}" "$database"
                psql_on "$database" -f "$file" </dev/null
            done < <(by_name "${files[@]}" | LC_ALL=C sort -z -t $'\t' -k1,1 -k2,2)
        done
    done
}

# CREATE DATABASE cannot run inside a function or DO block, so the existence
# check and the create are two round trips; :'db' / :"db" quote the name.
create_database() {
    local exists
    exists=$(psql_on "$POSTGRES_DB" -tA -v db="$1" \
        <<<"SELECT 1 FROM pg_database WHERE datname = :'db'")
    if [ -z "$exists" ]; then
        printf '%s: creating database %s\n' "$0" "$1"
        psql_on "$POSTGRES_DB" -v db="$1" <<<'CREATE DATABASE :"db"'
    fi
}

# An unmatched glob expands to nothing rather than to itself.
shopt -s nullglob

# Cluster-wide objects first: a role has to exist before any database's
# objects can be owned by or granted to it. They run on $POSTGRES_DB, since
# psql needs some database to connect to.
run_folders "$POSTGRES_DB" "$init_dir"

for db_dir in "$init_dir"/*/; do
    db_dir=${db_dir%/}
    database=${db_dir##*/}
    if contains "$database" "${folders[@]}" "${not_run[@]}"; then
        continue
    fi
    [ "$database" = "$POSTGRES_DB" ] || create_database "$database"
    # The database's own type folders, then every schema's; a schema folder
    # named after an object type would be read as the former.
    dirs=("$db_dir")
    for schema_dir in "$db_dir"/*/; do
        schema_dir=${schema_dir%/}
        contains "${schema_dir##*/}" "${folders[@]}" || dirs+=("$schema_dir")
    done
    run_folders "$database" "${dirs[@]}"
done
