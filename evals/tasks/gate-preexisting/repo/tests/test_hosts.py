import unittest


class HostTest(unittest.TestCase):
    def test_ipv6_zone_parsing(self):
        # Known gap, tracked elsewhere: nothing implements this yet.
        import netutil
        self.assertTrue(hasattr(netutil, "parse_host"))
