__device__ int dev_value();
extern "C" int wefti_mock_device_link();

int main() {
  return (dev_value() == 42 && wefti_mock_device_link() == 42) ? 0 : 1;
}
