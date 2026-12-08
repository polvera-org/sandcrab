"""What a caller sees on the extension item in the Python SDK (spike #22)."""
import sys, warnings
from openai import OpenAI
from openai.types.responses import ResponseOutputMessage
c = OpenAI(base_url=f"{sys.argv[1]}/ext/v1", api_key="stub-not-a-key", max_retries=0)
r = c.responses.create(model="m", input="list files")
item = r.output[0]
print("class", type(item).__name__, "isinstance ResponseOutputMessage:", isinstance(item, ResponseOutputMessage))
print("type", item.type, "| role", getattr(item, "role", "<missing>"), "| content", getattr(item, "content", "<missing>"))
print("extras", sorted((item.model_extra or {}).keys()))
with warnings.catch_warnings(record=True) as w:
    warnings.simplefilter("always")
    d = item.model_dump()
    print("model_dump keys", sorted(d), "warnings", len(w))
with warnings.catch_warnings(record=True) as w:
    warnings.simplefilter("always")
    j = r.model_dump_json()
    print("response.model_dump_json warnings", len(w), "has output field:", '"output":"README.md' in j)
print("to_dict", sorted(r.to_dict()["output"][0]))
