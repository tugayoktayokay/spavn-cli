import unittest

from textutil import initials


class InitialsTest(unittest.TestCase):
    def test_three_words(self):
        self.assertEqual(initials("ada king lovelace"), "A.K.L.")

    def test_single_word(self):
        self.assertEqual(initials("plato"), "P.")
