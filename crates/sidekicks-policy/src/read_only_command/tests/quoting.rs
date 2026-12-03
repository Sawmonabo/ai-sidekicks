//! Quoting and expansion, by the word's position.

use rstest::rstest;

use super::reads_only;

#[rstest]
#[case::dquote_ls_dquote_la("\"ls\" -la", true)]
#[case::squote_ls_squote_la("'ls' -la", true)]
#[case::dollar_squote_ls_squote_la("$'ls' -la", true)]
#[case::dollar_x_la("$x -la", false)]
#[case::dollar_paren_echo_ls_la("$(echo ls) -la", false)]
#[case::l_question_la("l? -la", false)]
#[case::l_backslash_newline_s_la("l\\\ns -la", true)]
#[case::dollar_dquote_cat_dquote_a_txt("$\"cat\" a.txt", false)]
#[case::rg_dquote_pre_eq_sh_dquote_foo("rg \"--pre=sh\" foo", false)]
#[case::rg_backslash_pre_eq_sh_foo("rg -\\-pre=sh foo", false)]
#[case::rg_dollar_squote_backslash_x2d_pre_eq_sh("rg $'\\x2d-pre=sh' foo", false)]
#[case::rg_dollar_x_foo("rg $x foo", false)]
#[case::rg_dollar_paren_echo_i_foo("rg $(echo -i) foo", false)]
#[case::rg_star_foo("rg -* foo", false)]
#[case::rg_backslash_newline_pre_eq_sh("rg --\\\npre=sh .", false)]
// zsh drops the backslash of an escape it does not know inside `$'…'`, bash keeps it.
#[case::rg_dollar_squote_unknown_escapes(r"rg $'\-\-pre=sh' foo", false)]
#[case::rg_e_carriage_return_pre_eq_sh("rg -e\r --pre=sh .", false)]
#[case::rg_e_foo("rg -e foo .", true)]
#[case::rg_e_dollar_x("rg -e $x .", false)]
#[case::rg_e_dollar_paren_echo_a("rg -e $(echo a) .", false)]
#[case::rg_e_dollar_squote_a_backslash_tb_squote("rg -e $'a\\tb' .", true)]
#[case::rg_f_tilde_patterns_txt_foo("rg -f ~/patterns.txt foo", true)]
#[case::head_n_dollar_brace_n_a_txt("head -n ${n} a.txt", true)]
#[case::rg_e_squote_star_rs_squote("rg -e '*.rs' .", true)]
#[case::head_n_dollar_n_a_txt("head -n $n a.txt", true)]
#[case::find_name_star("find . -name -*", false)]
#[case::git_log_author_star("git log --author -*", false)]
#[case::cat_dollar_x("cat $x", true)]
#[case::cat_dollar_brace_x_colon_a_txt("cat ${x:-a.txt}", true)]
#[case::cat_dollar_paren_ls("cat $(ls)", true)]
#[case::ls_star_ts("ls *.ts", true)]
#[case::cat_brace_a_comma_b_txt("cat {a,b}.txt", true)]
#[case::rg_foo_dollar_x("rg foo $x", false)]
#[case::find_src_star_name_x("find src/* -name x", false)]
#[case::cat_a_backslash_b_txt("cat a\\ b.txt", true)]
#[case::cat_dollar_squote_a_backslash_nb_squote("cat $'a\\nb'", true)]
#[case::rg_foo_tilde("rg foo ~", true)]
fn a_word_reads_only_as_the_shell_passes_it(#[case] line: &str, #[case] is_read_only: bool) {
    assert_eq!(reads_only(line), is_read_only, "{line:?}");
}
