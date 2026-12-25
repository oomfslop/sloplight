"""The web UI loads the translations at run time, so its build doesn't notice a broken one."""
import json
from pathlib import Path
import unittest

LOCALES = Path(__file__).resolve().parents[2] / 'src_assets/common/assets/web/public/assets/locale'


class LocaleCatalogs(unittest.TestCase):
    def test_every_catalog_is_a_non_empty_object(self):
        catalogs = list(LOCALES.rglob('*.json'))
        self.assertTrue(catalogs)
        for path in catalogs:
            with self.subTest(path=path.relative_to(LOCALES)):
                catalog = json.loads(path.read_text(encoding='utf-8'))
                self.assertIsInstance(catalog, dict)
                self.assertTrue(catalog)


if __name__ == '__main__':
    unittest.main()
