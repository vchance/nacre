#!/usr/bin/env python3
"""Tests of `find` in scripts/test-matrix.py: a line is found whole, or with whole pieces of the log inside it, and in no other way."""
import importlib.util
import os
import sys
import unittest

here = os.path.dirname(os.path.abspath(__file__))
spec = importlib.util.spec_from_file_location("test_matrix", os.path.join(here, "test-matrix.py"))
matrix = importlib.util.module_from_spec(spec)
sys.modules["test_matrix"] = matrix
spec.loader.exec_module(matrix)
find = matrix.find


class Find(unittest.TestCase):
    def test_a_whole_line_is_found_and_ends_where_it_does(self):
        self.assertEqual(find("abc\nthe shell exited with code 0\n> ", "exited with code 0"), 32)

    def test_a_short_line_is_found_whole_only(self):
        self.assertEqual(find("ab[kernel] x\ncd\n", "abcd"), -1)

    def test_code_1_and_a_0_after_it_is_not_code_0(self):
        self.assertEqual(find("demo exited with code 1\nsome text 0\n", "demo exited with code 0"), -1)
        self.assertEqual(find("demo exited with code 1\n[kernel] ok\nand 0", "demo exited with code 0"), -1)

    def test_10_bytes_is_not_0_bytes(self):
        self.assertEqual(find("startcheck: input 10 bytes\n", "startcheck: input 0 bytes"), -1)

    def test_a_piece_of_the_log_inside_the_line_is_allowed(self):
        text = "fetch: https://10.0.2.2:1 ref[kernel] tick 5\nXused: the server refused the connection\n"
        self.assertEqual(find(text, "fetch: https://10.0.2.2:1 refused: the server refused the connection"), -1)
        text = "fetch: https://10.0.2.2:1 refu[kernel] tick 5\nsed: the server refused the connection\n"
        self.assertEqual(find(text, "fetch: https://10.0.2.2:1 refused: the server refused the connection"), len(text) - 1)

    def test_two_pieces_inside_the_line(self):
        text = "the list is [kernel] a\ncut he[kernel] b\nre for a long time\n"
        want = "the list is cut here for a long time"
        self.assertEqual(find(text, want), len(text) - 1)

    def test_other_text_inside_is_not_allowed(self):
        self.assertEqual(find("startcheck: waiting and then startcheck: holding\n", "startcheck: holding a"), -1)
        self.assertEqual(find("startcheck: handle console at 0\nstartcheck: argument 1\n", "startcheck: holding"), -1)

    def test_a_piece_that_has_no_end_yet_is_not_whole(self):
        self.assertEqual(find("the line cut [kernel] still being wri", "the line cut here and more"), -1)

    def test_it_says_whether_pieces_were_inside(self):
        self.assertEqual(matrix.find_how("a fetch here\n", "fetch here"), (12, False))
        text = "fetch: refu[kernel] tick 5\nsed\n"
        self.assertEqual(matrix.find_how(text, "fetch: refused")[1], True)

    def test_the_loose_match_names_what_the_rule_refuses(self):
        text = "demo exited with code 1 and then 0\n"
        self.assertEqual(find(text, "demo exited with code 0"), -1)
        self.assertGreater(matrix.loose_find(text, "demo exited with code 0"), 0)

    def test_it_begins_from_start(self):
        text = "wanted line here\n" + "wanted line here\n"
        self.assertEqual(find(text, "wanted line here", 17), 33)


if __name__ == "__main__":
    unittest.main()
