//! Lists, pipelines, subshells, groups, compound commands and substitutions.

use rstest::rstest;

use super::reads_only;

#[rstest]
#[case::cat_a_pipe_head_3("cat a | head -3", true)]
#[case::ls_pipe_tee_out("ls | tee out", false)]
#[case::rg_l_x_pipe_xargs_rm("rg -l x | xargs rm", false)]
#[case::ls_amp_amp_pwd("ls && pwd", true)]
#[case::ls_pipe_pipe_pwd("ls || pwd", true)]
#[case::ls_semicolon_pwd("ls; pwd", true)]
#[case::ls_amp_pwd("ls & pwd", true)]
#[case::paren_ls_semicolon_pwd("(ls; pwd)", true)]
#[case::brace_ls_semicolon_pwd_semicolon("{ ls; pwd; }", true)]
#[case::bang_ls("! ls", true)]
#[case::ls_amp_amp_rm_a("ls && rm a", false)]
#[case::if_bracket_bracket_f_a_semicolon_then_cat_a("if [[ -f a ]]; then cat a; fi", true)]
#[case::case_x_in_a_ls_semicolon_semicolon_esac("case x in a) ls;; esac", true)]
#[case::select_x_in_a_semicolon_do_ls_semicolon_done("select x in a; do ls; done", false)]
#[case::f_paren_brace_ls_semicolon("f() { ls; }", true)]
#[case::ls_paren_brace_rm_a_semicolon_semicolon_ls("ls() { rm a; }; ls", false)]
#[case::bracket_bracket_v_x("[[ -v x ]]", false)]
#[case::bracket_bracket_1_eq_1("[[ 1 -eq 1 ]]", false)]
#[case::paren_paren_x("(( x ))", false)]
#[case::bracket_f_a("[ -f a ]", false)]
#[case::coproc_ls("coproc ls", true)]
#[case::echo_dollar_paren_ls("echo $(ls)", true)]
#[case::echo_dollar_paren_touch_f("echo $(touch f)", false)]
#[case::echo_backquote_ls_backquote("echo `ls`", true)]
#[case::echo_backquote_touch_f_backquote("echo `touch f`", false)]
#[case::echo_backquote_echo_backslash_backquote("echo `echo \\`touch f\\``", false)]
#[case::echo_dollar_paren_lt_a_txt("echo $(<a.txt)", true)]
#[case::dollar_paren_ls_la("$(ls) -la", false)]
#[case::cat_lt_paren_ls("cat <(ls)", true)]
#[case::cat_lt_paren_touch_f("cat <(touch f)", false)]
#[case::ls_gt_gt_paren_cat("ls > >(cat)", false)]
#[case::echo_dollar_paren_paren_1_plus_1("echo $((1+1))", false)]
#[case::line_not_read_whole("cat 'a", false)]
fn a_list_reads_only_when_each_command_reads(#[case] line: &str, #[case] is_read_only: bool) {
    assert_eq!(reads_only(line), is_read_only, "{line:?}");
}
