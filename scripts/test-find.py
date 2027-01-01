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

    def test_the_kernel_ends_the_open_line_before_its_own(self):
        # CAN, the plain colours and a line's end come before the kernel's line (docs/terminal.md).
        text = "fetch: https://10.0.2.2:1 ref\x18\x1b[0m\n[kernel] tick 5\nused: the server refused the connection\n"
        want = "fetch: https://10.0.2.2:1 refused: the server refused the connection"
        self.assertEqual(find(text, want), len(text) - 1)
        for preamble in ("\x18\x1b[0m\n", "\x1b[0m\n", "\n", "\x18\n", ""):
            text = "fetch: https://10.0.2.2:1 ref" + preamble + "[kernel] tick 5\nused: the server refused the connection\n"
            self.assertEqual(find(text, want), len(text) - 1, repr(preamble))

    def test_programs_that_write_to_the_log_are_pieces(self):
        for word in ("nvme: ", "igb: ", "usbnet: ", "console: "):
            text = "the list is cut he" + word + "x\nre for a while\n"
            self.assertEqual(find(text, "the list is cut here for a while"), len(text) - 1, word)

    def test_a_number_is_a_whole_number_in_a_line_that_says_it(self):
        said = matrix.posix_said
        self.assertEqual(find("1 check exited with code 126\n", said(1, "check", 1)), -1)
        self.assertEqual(find("17 check exited with code 7\n", said(7, "check", 7)), -1)
        self.assertEqual(find("\n7 check exited with code 7\n", said(7, "check", 7)), 27)

    def test_a_colour_before_a_whole_line_is_no_part_of_it(self):
        said = matrix.posix_said
        for colour in ("\x1b[0m", "\x1b[91m", "\x1b[1;32m"):
            text = f"{colour}1 full8 exited with code 7\n"
            self.assertEqual(find(text, said(1, "full8", 7)), len(text) - 1, repr(colour))
            self.assertEqual(find(f"{colour}11 full8 exited with code 7\n", said(1, "full8", 7)), -1)
        # Only a colour code: an `m` of a word is a letter like another.
        self.assertEqual(find("m1 full8 exited with code 7\n", said(1, "full8", 7)), -1)

    def test_it_begins_from_start(self):
        text = "wanted line here\n" + "wanted line here\n"
        self.assertEqual(find(text, "wanted line here", 17), 33)


if __name__ == "__main__":
    unittest.main()
