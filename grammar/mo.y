/* The executable grammar of Mo, Language Reference v0.1.
 *
 * This file is the authority on what Mo's syntax accepts; the reference's
 * grammar summary is written from it. Bison builds an LR(1) parser from it and
 * fails the build on any conflict (%expect 0), and the grammar
 * declares no operator precedence: every precedence level is its own rule. A
 * grammar Bison accepts that way is unambiguous, which is what decision D33
 * asks of Mo.
 *
 * Three things are outside the rules below:
 * - lexer.c decides where lines end (NL), and reads names, numbers and text,
 *   including the parts of interpolated text;
 * - ast.c checks what a context-free grammar can't: that a pattern is a
 *   pattern, what stands on the left of `=`, and how cases and records are
 *   built;
 * - meaning (types, names in scope, exhaustiveness) is the compiler's.
 */

%code top {
#include <stdio.h>
#include <string.h>
}

%code requires {
#include "ast.h"
#include "lexer.h"
}

%code provides {
int yylex(YYSTYPE *value, YYLTYPE *location, struct lexer *lx);
const char *mo_token_name(int token);
}

%code {
static void yyerror(YYLTYPE *location, struct lexer *lx, struct node **root, const char *message);

static struct node *OP(struct node *node, int token) {
    node->op = token;
    return node;
}

#define KIDS(...) (struct node *[]){__VA_ARGS__}
#define COUNT(...) ((int)(sizeof(KIDS(__VA_ARGS__)) / sizeof(struct node *)))
#define MK(kind, loc, ...) \
    mo_node(lx, (kind), (loc).first_line, (loc).first_column, COUNT(__VA_ARGS__), KIDS(__VA_ARGS__))
#define LEAF(kind, loc) mo_node(lx, (kind), (loc).first_line, (loc).first_column, 0, NULL)
#define ADD(list, kid) mo_node_append(lx, (list), (kid))
}

%define api.pure full
%define api.value.type {struct node *}
%define parse.error detailed
%define lr.type ielr
%locations
%param {struct lexer *lx}
%parse-param {struct node **root}
%expect 0

%token START_FILE START_FRAGMENT
%token NL "end of line"
%token NAME "name" CAPNAME "capitalized name" UNDERSCORE "_"
%token INT "whole number" DECIMAL "decimal number" FLOAT "floating-point number"
%token CHAR "character" BYTE "byte" TEXT "text"
%token TEXT_HEAD "text before #{" TEXT_MID "text between interpolations" TEXT_TAIL "text after }"
%token MODULE "module" EXPOSE "expose" USE "use" FN "fn" STRUCT "struct" ENUM "enum"
%token VAR "var" IF "if" ELSE "else" CASE "case" FOR "for" IN "in" WHILE "while" WITH "with"
%token BREAK "break" CONTINUE "continue" RETURN "return" TRY "try"
%token AND "and" OR "or" NOT "not" IS "is" IMPLIES "implies" TRUE "true" FALSE "false"
%token STOP "stop" PROMISE "promise" ALLOWS "allows" FORBIDS "forbids"
%token EXAMPLES "examples" TEST "test" ASSERT "assert" WHERE "where" END "end"
%token API "api" ACTOR "actor"
%token SERVICE
%token LPAREN "(" RPAREN ")" LBRACK "[" RBRACK "]" LBRACE "{" RBRACE "}"
%token COMMA "," COLON ":" DOT "." DOTDOT ".." BAR "|"
%token ASSIGN "=" PLUSEQ "+=" MINUSEQ "-="
%token EQ "==" NE "!=" LT "<" LE "<=" GT ">" GE ">="
%token PLUS "+" MINUS "-" STAR "*" SLASH "/" PERCENT "%"
%token SOFT_STATE "state" SOFT_CALLS "calls" SOFT_EVERY "every"
%token SOFT_FROM "from" SOFT_ON "on"
%token SOFT_PORT "port" SOFT_CORS "cors" SOFT_SQLITE "sqlite"
%token SOFT_AUTH "auth" SOFT_VIA "via"
%token SOFT_GET "get" SOFT_POST "post" SOFT_PUT "put" SOFT_PATCH "patch" SOFT_DELETE "delete"
%token SOFT_STATIC "static" SOFT_JOB "job" SOFT_WRAP "wrap" SOFT_SCOPE "scope" SOFT_MCP "mcp" SOFT_STATUS "status" SOFT_TOOL "tool" SOFT_DURABLE "durable"
%token SOFT_ABILITY "ability" SOFT_AS "as"

/* `x or return` takes its value greedily: when a name can follow the whole
 * expression (only the `every` clause's handler does that), the name is the
 * return's value, never the start of a bare `or return` followed by a handler.
 * These are the grammar's only precedence rules; nothing else conflicts. */
%nonassoc RETURN
%nonassoc NAME SOFT_STATE SOFT_CALLS SOFT_EVERY SOFT_FROM
%nonassoc SOFT_ON SOFT_PORT SOFT_CORS SOFT_SQLITE SOFT_AUTH SOFT_VIA SOFT_GET SOFT_POST
%nonassoc SOFT_PUT SOFT_PATCH SOFT_DELETE SOFT_STATIC SOFT_JOB SOFT_WRAP SOFT_SCOPE SOFT_MCP SOFT_STATUS SOFT_TOOL SOFT_DURABLE SOFT_ABILITY SOFT_AS
%nonassoc OR_EXIT_END
%nonassoc IMPLIES

%start start

%%

start
    : START_FILE file                       { *root = $2; }
    | START_FRAGMENT fragment               { *root = $2; }
    ;

/* A file is one module. A fragment, as the reference's examples show code, is
 * declarations and statements in any order, with an optional module header. */
file
    : module_header top_items               { $$ = MK(K_FILE, @$, $1, $2); }
    ;

fragment
    : fragment_items                        { $$ = MK(K_FILE, @$, NULL, $1); }
    | module_header fragment_items          { $$ = MK(K_FILE, @$, $1, $2); }
    ;

/* Modules */

identifier
    : NAME
    | SOFT_STATE
    | SOFT_CALLS
    | SOFT_EVERY
    | SOFT_FROM
    | SOFT_ON
    | SOFT_PORT
    | SOFT_CORS
    | SOFT_SQLITE
    | SOFT_AUTH
    | SOFT_VIA
    | SOFT_GET
    | SOFT_POST
    | SOFT_PUT
    | SOFT_PATCH
    | SOFT_DELETE
    | SOFT_STATIC
    | SOFT_JOB
    | SOFT_WRAP
    | SOFT_SCOPE
    | SOFT_MCP
    | SOFT_STATUS
    | SOFT_TOOL
    | SOFT_DURABLE
    | SOFT_ABILITY
    | SOFT_AS
    ;

module_header
    : "module" module_path NL expose uses   { $$ = MK(K_MODULE, @$, $2, $4, $5); }
    ;

module_path
    : CAPNAME                               { $$ = MK(K_LIST_OF, @$, $1); }
    | module_path "." CAPNAME               { $$ = ADD($1, $3); }
    ;

expose
    : %empty                                { $$ = NULL; }
    | "expose" expose_items NL              { $$ = $2; }
    ;

expose_items
    : expose_item                           { $$ = MK(K_EXPOSE, @$, $1); }
    | expose_items "," expose_item          { $$ = ADD($1, $3); }
    ;

expose_item
    : identifier
    | CAPNAME
    | CAPNAME "(" ".." ")"                  { $$ = MK(K_EXPOSE_ALL, @$, $1); }
    ;

uses
    : %empty                                { $$ = LEAF(K_LIST_OF, @$); }
    | uses use                              { $$ = ADD($1, $2); }
    ;

use
    : "use" module_path NL                  { $$ = MK(K_USE, @$, $2, NULL, NULL); }
    | "use" module_path "as" CAPNAME NL     { $$ = MK(K_USE, @$, $2, NULL, $4); }
    | "use" module_path "{" use_items "}" NL
                                            { $$ = MK(K_USE, @$, $2, $4, NULL); }
    | "use" module_path "as" CAPNAME "{" use_items "}" NL
                                            { $$ = MK(K_USE, @$, $2, $6, $4); }
    ;

use_items
    : use_item                              { $$ = MK(K_LIST_OF, @$, $1); }
    | use_items "," use_item                { $$ = ADD($1, $3); }
    ;

use_item
    : identifier
    | CAPNAME
    ;

top_items
    : %empty                                { $$ = LEAF(K_LIST_OF, @$); }
    | top_items top_item                    { $$ = ADD($1, $2); }
    ;

top_item
    : function
    | struct
    | enum
    | ability_decl
    | test
    | actor_decl
    | api_decl
    | identifier "=" expr NL                { $$ = MK(K_CONST, @$, $1, $3); }
    ;

fragment_items
    : %empty                                { $$ = LEAF(K_LIST_OF, @$); }
    | fragment_items fragment_item          { $$ = ADD($1, $2); }
    ;

fragment_item
    : function
    | struct
    | enum
    | ability_decl
    | test
    | actor_decl
    | api_decl
    | statement
    ;

actor_decl
    : "actor" CAPNAME NL actor_clauses "end" NL
                                            { $$ = MK(K_ACTOR, @$, $2, $4); }
    | "durable" "actor" CAPNAME NL actor_clauses "end" NL
                                            { $$ = MK(K_ACTOR, @$, $3, $5); }
    ;

actor_clauses
    : %empty                                { $$ = LEAF(K_LIST_OF, @$); }
    | actor_clauses actor_clause            { $$ = ADD($1, $2); }
    ;

actor_clause
    : "state" type "=" expr NL             { $$ = MK(K_SERVICE_STATE, @$, $2, $4); }
    | "calls" actor_tools NL                { $$ = MK(K_ACTOR_CALLS, @$, $2); }
    | "every" expr identifier NL            { $$ = MK(K_SERVICE_EVERY, @$, $2, $3); }
    | promise
    ;

actor_tools
    : identifier                            { $$ = MK(K_LIST_OF, @$, $1); }
    | actor_tools "," identifier            { $$ = ADD($1, $3); }
    ;

api_decl
    : "api" NL api_clauses "end" NL         { $$ = MK(K_API, @$, $3); }
    ;

api_clauses
    : %empty                                { $$ = LEAF(K_LIST_OF, @$); }
    | api_clauses api_clause                { $$ = ADD($1, $2); }
    ;

api_clause
    : "port" INT NL                         { $$ = MK(K_API_PORT, @$, $2); }
    | "cors" TEXT NL                        { $$ = MK(K_API_CORS, @$, $2); }
    | "sqlite" identifier "from" TEXT NL    { $$ = MK(K_API_SQLITE, @$, $2, $4); }
    | "actor" identifier ":" type NL        { $$ = MK(K_API_ACTOR, @$, $2, $4); }
    | "auth" type "via" api_handler NL      { $$ = MK(K_API_AUTH, @$, $2, $4); }
    | "static" TEXT "from" TEXT NL          { $$ = MK(K_API_STATIC, @$, $2, $4); }
    | "job" TEXT api_handler NL             { $$ = MK(K_API_JOB, @$, $2, $3, NULL); }
    | "job" TEXT api_handler "every" expr NL
                                            { $$ = MK(K_API_JOB, @$, $2, $3, $5); }
    | api_wrap
    | api_route
    | api_scope
    | api_mcp
    | "status" type_name api_status_fields "=" INT NL
                                            { $$ = MK(K_API_STATUS, @$, $2, $3, $5); }
    ;

api_handler
    : identifier
    | CAPNAME "." identifier                { $$ = MK(K_QUALIFIED, @$, $1, $3); }
    ;

mcp_handler
    : api_handler
    | CAPNAME "." CAPNAME "." identifier    { $$ = MK(K_QUALIFIED, @$, MK(K_QUALIFIED, @1, $1, $3), $5); }
    ;

api_wrap
    : "wrap" api_handler NL                 { $$ = MK(K_API_WRAP, @$, $2); }
    ;

api_route
    : api_method TEXT api_handler NL        { $$ = MK(K_API_ROUTE, @$, $1, $2, $3); }
    ;

api_scope
    : "scope" TEXT NL api_scope_items "end" NL
                                            { $$ = MK(K_API_SCOPE, @$, $2, $4); }
    ;

api_mcp
    : "mcp" TEXT NL api_mcp_items "end" NL  { $$ = MK(K_API_MCP, @$, $2, $4); }
    ;

api_mcp_items
    : %empty                                { $$ = LEAF(K_LIST_OF, @$); }
    | api_mcp_items api_mcp_item            { $$ = ADD($1, $2); }
    ;

api_mcp_item
    : mcp_handler NL                        { $$ = MK(K_API_MCP_TOOL, @$, NULL, NULL, $1); }
    | TEXT mcp_handler NL                   { $$ = MK(K_API_MCP_TOOL, @$, NULL, $1, $2); }
    | "tool" mcp_handler NL                 { $$ = MK(K_API_MCP_TOOL, @$, $1, NULL, $2); }
    | "tool" TEXT mcp_handler NL            { $$ = MK(K_API_MCP_TOOL, @$, $1, $2, $3); }
    ;

api_scope_items
    : %empty                                { $$ = LEAF(K_LIST_OF, @$); }
    | api_scope_items api_scope_item        { $$ = ADD($1, $2); }
    ;

api_scope_item
    : api_route
    | api_scope
    | api_mcp
    | api_wrap
    ;

api_method
    : "get"
    | "post"
    | "put"
    | "patch"
    | "delete"
    ;

api_status_fields
    : %empty                                { $$ = NULL; }
    | "(" api_status_wildcards ")"          { $$ = $2; }
    ;

api_status_wildcards
    : "_"                                   { $$ = MK(K_LIST_OF, @$, $1); }
    | api_status_wildcards "," "_"          { $$ = ADD($1, $3); }
    ;

/* Types */

type
    : type_name                             { $$ = MK(K_TYPE, @$, $1); }
    | type_name "(" types ")"               { $$ = MK(K_TYPE, @$, $1, $3); }
    | "(" type "," types ")"                { $$ = MK(K_TYPE, @$, $2, $4); }
    | "fn" "(" ")" function_result          { $$ = MK(K_TYPE, @$, $4); }
    | "fn" "(" types ")" function_result    { $$ = MK(K_TYPE, @$, $3, $5); }
    ;

type_name
    : CAPNAME
    | CAPNAME "." CAPNAME                   { $$ = MK(K_QUALIFIED, @$, $1, $3); }
    ;

types
    : type                                  { $$ = MK(K_LIST_OF, @$, $1); }
    | types "," type                        { $$ = ADD($1, $3); }
    ;

function_result
    : %empty                                { $$ = NULL; }
    | ":" type                              { $$ = $2; }
    ;

type_parameters
    : %empty                                { $$ = NULL; }
    | "(" capnames ")"                      { $$ = $2; }
    ;

capnames
    : CAPNAME                               { $$ = MK(K_LIST_OF, @$, $1); }
    | capnames "," CAPNAME                  { $$ = ADD($1, $3); }
    ;

/* Records and choice types */

struct
    : "struct" CAPNAME type_parameters NL fields "end" NL
                                            { $$ = MK(K_STRUCT, @$, $2, $3, $5); }
    ;

fields
    : %empty                                { $$ = LEAF(K_LIST_OF, @$); }
    | fields identifier ":" type opt_wire_name NL
                                            { struct node *f = MK(K_FIELD, @2, $2, $4); $$ = ADD($1, $5 ? ADD(f, $5) : f); }
    ;

enum
    : "enum" CAPNAME type_parameters NL cases "end" NL
                                            { $$ = MK(K_ENUM, @$, $2, $3, $5); }
    ;

cases
    : %empty                                { $$ = LEAF(K_LIST_OF, @$); }
    | cases case NL                         { $$ = ADD($1, $2); }
    ;

case
    : CAPNAME opt_wire_name                 { struct node *c = MK(K_CASE_DECL, @$, $1, NULL); $$ = $2 ? ADD(c, $2) : c; }
    | CAPNAME "(" type ")" opt_wire_name    { struct node *c = MK(K_CASE_DECL, @$, $1, $3); $$ = $5 ? ADD(c, $5) : c; }
    | CAPNAME "(" named_fields comma ")" opt_wire_name
                                            { struct node *c = MK(K_CASE_DECL, @$, $1, $3); $$ = $6 ? ADD(c, $6) : c; }
    ;

named_fields
    : identifier ":" type opt_wire_name     { struct node *f = MK(K_FIELD, @$, $1, $3); $$ = MK(K_LIST_OF, @$, $4 ? ADD(f, $4) : f); }
    | named_fields "," identifier ":" type opt_wire_name
                                            { struct node *f = MK(K_FIELD, @3, $3, $5); $$ = ADD($1, $6 ? ADD(f, $6) : f); }
    ;

opt_wire_name
    : %empty                                { $$ = NULL; }
    | "as" TEXT                             { $$ = $2; }
    ;

/* Functions */

function
    : "fn" identifier opt_fn_type_params "(" parameters ")" function_result where NL specification statements "end" NL
                                            { $$ = MK(K_FN, @$, $2, $5, $7, $8, $10, $11, $3); }
    ;

opt_fn_type_params
    : %empty                                { $$ = NULL; }
    | "[" capnames "]"                      { $$ = $2; }
    ;

ability_decl
    : "ability" CAPNAME NL ability_methods "end" NL
                                            { $$ = MK(K_ABILITY, @$, $2, $4); }
    ;

ability_methods
    : %empty                                { $$ = LEAF(K_LIST_OF, @$); }
    | ability_methods ability_method        { $$ = ADD($1, $2); }
    ;

ability_method
    : "fn" identifier "(" parameters ")" function_result NL
                                            { $$ = MK(K_ABILITY_METHOD, @$, $2, $4, $6); }
    ;

parameters
    : %empty                                { $$ = LEAF(K_LIST_OF, @$); }
    | parameter_list comma
    ;

parameter_list
    : parameter                             { $$ = MK(K_LIST_OF, @$, $1); }
    | parameter_list "," parameter          { $$ = ADD($1, $3); }
    ;

parameter
    : identifier ":" type                   { $$ = MK(K_PARAM, @$, $1, $3); }
    ;

where
    : %empty                                { $$ = NULL; }
    | "where" constraints                   { $$ = $2; }
    ;

constraints
    : constraint                            { $$ = MK(K_WHERE, @$, $1); }
    | constraints "," constraint            { $$ = ADD($1, $3); }
    ;

constraint
    : CAPNAME ":" type_name                 { $$ = MK(K_LIST_OF, @$, $1, $3); }
    | constraint "+" type_name              { $$ = ADD($1, $3); }
    ;

comma
    : %empty                                { $$ = NULL; }
    | ","                                   { $$ = NULL; }
    ;

/* Promises and examples come first in a function's body: its specification. */

specification
    : %empty                                { $$ = LEAF(K_LIST_OF, @$); }
    | specification promise                 { $$ = ADD($1, $2); }
    | specification examples                { $$ = ADD($1, $2); }
    ;

promise
    : "promise" promise_label promise_tool NL lines anchors "end" NL
                                            { $$ = MK(K_PROMISE, @$, $2, $5, $6, $3); }
    ;

promise_label
    : %empty                                { $$ = NULL; }
    | TEXT                                  { $$ = $1; }
    ;

promise_tool
    : %empty                                { $$ = NULL; }
    | "on" identifier                       { $$ = $2; }
    ;

anchors
    : %empty                                { $$ = LEAF(K_LIST_OF, @$); }
    | anchors anchor                        { $$ = ADD($1, $2); }
    ;

anchor
    : "allows" anchor_values NL             { $$ = OP(MK(K_ANCHOR, @$, $2), ALLOWS); }
    | "forbids" anchor_values NL            { $$ = OP(MK(K_ANCHOR, @$, $2), FORBIDS); }
    ;

anchor_values
    : identifier ":" expr                   { $$ = MK(K_LIST_OF, @$, MK(K_NAMED_ARG, @$, $1, $3)); }
    | anchor_values "," identifier ":" expr { $$ = ADD($1, MK(K_NAMED_ARG, @3, $3, $5)); }
    ;

examples
    : "examples" NL lines "end" NL          { $$ = MK(K_EXAMPLES, @$, $3); }
    ;

lines
    : expr NL                               { $$ = MK(K_LIST_OF, @$, $1); }
    | lines expr NL                         { $$ = ADD($1, $2); }
    ;

test
    : "test" TEXT NL statements "end" NL    { $$ = MK(K_TEST, @$, $2, $4); }
    ;

/* Statements */

statements
    : %empty                                { $$ = LEAF(K_LIST_OF, @$); }
    | statements statement                  { $$ = ADD($1, $2); }
    ;

statement
    : simple_statement NL
    | "for" binder "in" expr NL statements "end" NL
                                            { $$ = MK(K_FOR, @$, $2, $4, $6); }
    | "while" condition NL statements "end" NL
                                            { $$ = MK(K_WHILE, @$, $2, $4); }
    ;

/* A statement that starts on one line, so it can also stand on a case arm's
 * line. A block `if` stands only here, as a statement or after `=`: after
 * `return`, `if` starts a guard (`return x if c`) or a one-line `if`. A guard,
 * a trailing `if`, is allowed only on the three early exits: return, break and
 * continue. */
simple_statement
    : expr                                  { $$ = MK(K_EXPR_STMT, @$, $1); }
    | block_if                              { $$ = MK(K_EXPR_STMT, @$, $1); }
    | expr "=" expr                         { $$ = MK(K_BIND, @$, $1, $3); }
    | expr "=" block_if                     { $$ = MK(K_BIND, @$, $1, $3); }
    | expr "+=" expr                        { $$ = MK(K_ADD_ASSIGN, @$, $1, $3); }
    | expr "-=" expr                        { $$ = MK(K_SUB_ASSIGN, @$, $1, $3); }
    | "var" identifier "=" expr             { $$ = MK(K_VAR, @$, $2, $4); }
    | "var" identifier "=" block_if         { $$ = MK(K_VAR, @$, $2, $4); }
    | "var" identifier ":" type "=" expr    { $$ = MK(K_VAR, @$, $2, $6, $4); }
    | "var" identifier ":" type "=" block_if
                                            { $$ = MK(K_VAR, @$, $2, $6, $4); }
    | "return"                              { $$ = MK(K_RETURN, @$, NULL, NULL); }
    | "return" expr                         { $$ = MK(K_RETURN, @$, $2, NULL); }
    | "return" "if" condition               { $$ = MK(K_RETURN, @$, NULL, $3); }
    | "return" expr "if" condition          { $$ = MK(K_RETURN, @$, $2, $4); }
    | "break"                               { $$ = MK(K_BREAK, @$, NULL); }
    | "break" "if" condition                { $$ = MK(K_BREAK, @$, $3); }
    | "continue"                            { $$ = MK(K_CONTINUE, @$, NULL); }
    | "continue" "if" condition             { $$ = MK(K_CONTINUE, @$, $3); }
    | "assert" expr                         { $$ = MK(K_ASSERT, @$, $2); }
    ;

binder
    : identifier                            { $$ = MK(K_BINDER, @$, $1); }
    | "_"                                   { $$ = MK(K_BINDER, @$, $1); }
    | "(" binders ")"                       { $$ = $2; }
    ;

binders
    : binder "," binder                     { $$ = MK(K_TUPLE, @$, $1, $3); }
    | binders "," binder                    { $$ = ADD($1, $3); }
    ;

/* Expressions, from the loosest operator to the tightest */

expr
    : line_if
    | implies
    ;

condition
    : implies
    ;

/* `if c: a else: b` is a value on one line; `else if` chains it. */
line_if
    : "if" implies ":" implies "else" line_else
                                            { $$ = MK(K_LINE_IF, @$, $2, $4, $6); }
    ;

line_else
    : ":" expr                              { $$ = $2; }
    | line_if
    ;

implies
    : or_exit                               %prec OR_EXIT_END
    | or_exit "implies" or_exit             { $$ = OP(MK(K_BINARY, @$, $1, $3), IMPLIES); }
    ;

or_exit
    : or
    | or "or" "return"                      { $$ = OP(MK(K_BINARY, @$, $1, MK(K_RETURN, @3, NULL, NULL)), OR); }
    | or "or" "return" implies              { $$ = OP(MK(K_BINARY, @$, $1, MK(K_RETURN, @3, $4, NULL)), OR); }
    | or "or" "break"                       { $$ = OP(MK(K_BINARY, @$, $1, MK(K_BREAK, @3, NULL)), OR); }
    | or "or" "continue"                    { $$ = OP(MK(K_BINARY, @$, $1, MK(K_CONTINUE, @3, NULL)), OR); }
    ;

or
    : and
    | or "or" and                           { $$ = OP(MK(K_BINARY, @$, $1, $3), OR); }
    ;

and
    : not
    | and "and" not                         { $$ = OP(MK(K_BINARY, @$, $1, $3), AND); }
    ;

not
    : comparison
    | "not" not                             { $$ = MK(K_NOT, @$, $2); }
    ;

comparison
    : range
    | range comparison_operator range       { $$ = OP(MK(K_BINARY, @$, $1, $3), $2->op); }
    | range "is" unary                      { $$ = MK(K_IS, @$, $1, $3); }
    ;

comparison_operator
    : "==" | "!=" | "<" | "<=" | ">" | ">="
    ;

range
    : sum
    | sum ".." sum                          { $$ = MK(K_RANGE, @$, $1, $3); }
    ;

sum
    : product
    | sum "+" product                       { $$ = OP(MK(K_BINARY, @$, $1, $3), PLUS); }
    | sum "-" product                       { $$ = OP(MK(K_BINARY, @$, $1, $3), MINUS); }
    ;

product
    : unary
    | product "*" unary                     { $$ = OP(MK(K_BINARY, @$, $1, $3), STAR); }
    | product "/" unary                     { $$ = OP(MK(K_BINARY, @$, $1, $3), SLASH); }
    | product "%" unary                     { $$ = OP(MK(K_BINARY, @$, $1, $3), PERCENT); }
    ;

unary
    : postfix
    | "-" unary                             { $$ = MK(K_NEGATE, @$, $2); }
    | "try" unary                           { $$ = MK(K_TRY, @$, $2); }
    | "stop" unary                          { $$ = MK(K_STOP, @$, $2); }
    ;

postfix
    : primary
    | postfix "." identifier                { $$ = MK(K_FIELD_ACCESS, @$, $1, $3); }
    | postfix "." CAPNAME                   { $$ = MK(K_QUALIFIED, @$, $1, $3); }
    | postfix "." INT                       { $$ = MK(K_POSITION, @$, $1, $3); }
    | postfix "[" types "]"                 { $$ = MK(K_TYPE_ARGS, @$, $1, $3); }
    | postfix "(" arguments ")"             { $$ = MK(K_CALL, @$, $1, $3); }
    | postfix "with" "{" record_updates comma "}"
                                            { $$ = MK(K_RECORD_UPDATE, @$, $1, $4); }
    ;

record_updates
    : identifier ":" expr                   { $$ = MK(K_LIST_OF, @$, MK(K_NAMED_ARG, @$, $1, $3)); }
    | record_updates "," identifier ":" expr
                                            { $$ = ADD($1, MK(K_NAMED_ARG, @3, $3, $5)); }
    ;

arguments
    : %empty                                { $$ = LEAF(K_LIST_OF, @$); }
    | argument_list comma
    ;

argument_list
    : argument                              { $$ = MK(K_LIST_OF, @$, $1); }
    | argument_list "," argument            { $$ = ADD($1, $3); }
    ;

argument
    : expr
    | identifier ":" expr                   { $$ = MK(K_NAMED_ARG, @$, $1, $3); }
    | ".."                                  { $$ = MK(K_REST, @$, NULL); }
    ;

primary
    : INT
    | DECIMAL
    | FLOAT
    | CHAR
    | BYTE
    | text
    | identifier
    | CAPNAME
    | "_"
    | "true"
    | "false"
    | "(" expr ")"                          { $$ = MK(K_GROUP, @$, $2); }
    | "(" expr "," elements comma ")"       { $$ = MK(K_TUPLE, @$, $2);
                                              for (int i = 0; i < $4->count; i++) {
                                                  $$ = ADD($$, $4->kids[i]);
                                              } }
    | "[" "]"                               { $$ = LEAF(K_LIST, @$); }
    | "[" list_items comma "]"              { $$ = $2; }
    | "{" "}"                               { $$ = LEAF(K_MAP, @$); }
    | "{" map_entries comma "}"             { $$ = $2; }
    | case_expr
    | lambda
    ;

/* The tuple's elements after its first. */
elements
    : expr                                  { $$ = MK(K_LIST_OF, @$, $1); }
    | elements "," expr                     { $$ = ADD($1, $3); }
    ;

list_items
    : list_item                             { $$ = MK(K_LIST, @$, $1); }
    | list_items "," list_item              { $$ = ADD($1, $3); }
    ;

list_item
    : expr
    | ".." identifier                       { $$ = MK(K_REST, @$, $2); }
    | ".." "_"                              { $$ = MK(K_REST, @$, $2); }
    ;

map_entries
    : map_entry                             { $$ = MK(K_MAP, @$, $1); }
    | map_entries "," map_entry             { $$ = ADD($1, $3); }
    ;

map_entry
    : implies ":" expr                      { $$ = MK(K_MAP_ENTRY, @$, $1, $3); }
    ;

text
    : TEXT
    | TEXT_HEAD expr text_rest              { $$ = ADD(ADD(MK(K_TEXT_INTERPOLATED, @$, $1), $2), $3); }
    ;

/* The rest of an interpolated text: a right-nested spine of mid/expr pairs ending in a tail. */
text_rest
    : TEXT_TAIL                             { $$ = $1; }
    | TEXT_MID expr text_rest               { $$ = MK(K_TEXT_INTERPOLATED, @$, $1, $2, $3); }
    ;

block_if
    : "if" condition NL statements else "end"
                                            { $$ = MK(K_IF, @$, $2, $4, $5); }
    ;

else
    : %empty                                { $$ = NULL; }
    | "else" NL statements                  { $$ = MK(K_ELSE, @$, $3); }
    | "else" "if" condition NL statements else
                                            { $$ = MK(K_IF, @$, $3, $5, $6); }
    ;

/* A case's lines are arms and statements: each statement belongs to the arm
 * above it. Keeping them flat lets an arm's block end wherever the next arm
 * begins, with no marker. ast.c checks that the first line is an arm. */
case_expr
    : "case" expr NL case_lines "end"       { $$ = MK(K_CASE, @$, $2, $4); }
    ;

case_lines
    : %empty                                { $$ = LEAF(K_LIST_OF, @$); }
    | case_lines case_line                  { $$ = ADD($1, $2); }
    ;

case_line
    : arm_head ":" NL                       { $$ = MK(K_ARM, @$, $1->kids[0], $1->kids[1], NULL); }
    | arm_head ":" simple_statement NL      { $$ = MK(K_ARM, @$, $1->kids[0], $1->kids[1], $3); }
    | "else" ":" NL                         { $$ = MK(K_ELSE_ARM, @$, NULL); }
    | "else" ":" simple_statement NL        { $$ = MK(K_ELSE_ARM, @$, $3); }
    | statement
    ;

arm_head
    : alternatives                          { $$ = MK(K_LIST_OF, @$, $1, NULL); }
    | alternatives "if" condition           { $$ = MK(K_LIST_OF, @$, $1, $3); }
    ;

alternatives
    : unary                                 { $$ = MK(K_LIST_OF, @$, $1); }
    | alternatives "|" unary                { $$ = ADD($1, $3); }
    ;

lambda
    : "fn" "(" lambda_parameters ")" expr "end"
                                            { $$ = MK(K_LAMBDA, @$, $3, $5); }
    | "fn" "(" lambda_parameters ")" NL statements "end"
                                            { $$ = MK(K_LAMBDA, @$, $3, $6); }
    ;

lambda_parameters
    : %empty                                { $$ = LEAF(K_LIST_OF, @$); }
    | lambda_parameter_list
    ;

lambda_parameter_list
    : lambda_parameter                      { $$ = MK(K_LIST_OF, @$, $1); }
    | lambda_parameter_list "," lambda_parameter
                                            { $$ = ADD($1, $3); }
    ;

lambda_parameter
    : identifier
    | "_"
    ;

%%

static void yyerror(YYLTYPE *location, struct lexer *lx, struct node **root, const char *message) {
    (void)root;
    const char *prefix = "syntax error, ";
    size_t length = sizeof "syntax error, " - 1;
    if (strncmp(message, prefix, length) == 0) {
        message += length;
    }
    // A word from another language, at the error or just before it, gets advice.
    const char *advice = NULL;
    const unsigned char *word = NULL;
    size_t word_length = 0;
    if (lx->last == NAME) {
        word = lx->src + lx->last_start;
        word_length = lx->last_length;
        advice = mo_other_spelling(word, word_length);
    }
    if (advice == NULL && lx->previous_length > 0) {
        word = lx->src + lx->previous_start;
        word_length = lx->previous_length;
        advice = mo_other_spelling(word, word_length);
    }
    if (advice != NULL) {
        mo_lexer_error(lx, location->first_line, location->first_column, "%s (%.*s is not Mo: %s)",
                       message, (int)word_length, (const char *)word, advice);
    } else if (lx->last == EXAMPLES || lx->last == PROMISE) {
        mo_lexer_error(lx, location->first_line, location->first_column,
                       "%s: examples and promises come first in a function's body", message);
    } else {
        mo_lexer_error(lx, location->first_line, location->first_column, "%s", message);
    }
}

const char *mo_token_name(int token) {
    return yysymbol_name(YYTRANSLATE(token));
}
