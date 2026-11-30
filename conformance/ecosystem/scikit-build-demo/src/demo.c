// SPDX-License-Identifier: MIT OR Apache-2.0
#include <Python.h>

static struct PyModuleDef module = {
    PyModuleDef_HEAD_INIT, "wefti_scikit_probe", 0, -1, 0, 0, 0, 0, 0
};

PyMODINIT_FUNC PyInit_wefti_scikit_probe(void)
{
    return PyModule_Create(&module);
}
