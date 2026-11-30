#ifndef WEFTI_MOCK_SPIRV_FIXUPS
#error "Missing spirv_fixups.h include"
#endif
extern "C" int wefti_mock_chipstar_rt();
int main() {
  return wefti_mock_chipstar_rt() == 88 ? 0 : 1;
}
