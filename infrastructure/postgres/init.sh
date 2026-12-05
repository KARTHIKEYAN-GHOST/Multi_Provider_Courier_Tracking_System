#!/bin/sh
# Runs once, when the data volume is first initialised.
# Creates the test database and the Engine's own account; all application tables come from
# Engine migrations, which run as that account and so belong to it.
#
# The Engine's account (ENGINE_DB_USER, bug fixes M2) is no superuser: it may log in, owns the
# application database (so it can run every migration, and owns what they create), and can
# create no roles and no databases. POSTGRES_USER stays the superuser for administration and
# for the Engine's tests on the host, which create temporary databases. A database made before
# this account existed gets it from infrastructure/rotate-passwords.sh.
set -eu

: "${ENGINE_DB_USER:?ENGINE_DB_USER is not set}"
: "${ENGINE_DB_PASSWORD:?ENGINE_DB_PASSWORD is not set}"

# Values reach psql on standard input as variables (never on a command line) and are quoted by
# psql (:'name' as a literal, :"name" as an identifier).
psql -v ON_ERROR_STOP=1 -q --username "$POSTGRES_USER" --dbname "$POSTGRES_DB" <<SQL
\\set test_db '${POSTGRES_TEST_DB}'
\\set admin '${POSTGRES_USER}'
\\set app_db '${POSTGRES_DB}'
\\set engine '${ENGINE_DB_USER}'
\\set engine_password '${ENGINE_DB_PASSWORD}'
CREATE DATABASE :"test_db" OWNER :"admin";
CREATE ROLE :"engine" LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION NOBYPASSRLS
    PASSWORD :'engine_password';
ALTER DATABASE :"app_db" OWNER TO :"engine";
SQL
