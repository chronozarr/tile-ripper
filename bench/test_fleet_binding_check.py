import unittest

import numpy as np

import fleet_binding_check as check

INT16 = np.array([[1, -1], [0, 2]], dtype=np.int16)


class ArrayFingerprintTests(unittest.TestCase):
    def test_int16_vector(self):
        self.assertEqual(
            check.array_fingerprint(INT16, 10, 20), (4, 0x05E36E3BA07ACEDE)
        )

    def test_float32_vector(self):
        array = np.array([[1.5]], dtype=np.float32)
        self.assertEqual(check.array_fingerprint(array, 1, 0), (1, 0x90381B814F8718CA))

    def test_uint16_vector(self):
        array = np.array([[5]], dtype=np.uint16)
        self.assertEqual(check.array_fingerprint(array, 7, 3)[1], 0x431094BD35C2AFEF)

    def test_split_rows_match_the_whole(self):
        whole = {}
        check.add(whole, "a", *check.array_fingerprint(INT16, 10, 20))
        split = {}
        check.add(split, "a", *check.array_fingerprint(INT16[:1], 10, 20))
        check.add(split, "a", *check.array_fingerprint(INT16[1:], 10, 21))
        self.assertEqual(split, whole)

    def test_to_hex_pads_to_16_digits(self):
        samples = {}
        check.add(samples, "a", 1, 0xAB)
        self.assertEqual(
            check.to_hex(samples), {"a": {"count": 1, "checksum": "00000000000000ab"}}
        )


if __name__ == "__main__":
    unittest.main()
