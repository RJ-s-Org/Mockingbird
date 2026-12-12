package provider

import (
	"context"
	"testing"

	"github.com/hashicorp/terraform-plugin-framework/resource"
	"github.com/hashicorp/terraform-plugin-framework/resource/schema"
	"github.com/hashicorp/terraform-plugin-framework/resource/schema/defaults"
	"github.com/hashicorp/terraform-plugin-framework/schema/validator"
	"github.com/hashicorp/terraform-plugin-framework/types"
)

// The mock's unknown_ids takes every value the Admin API accepts and answers
// ("inferred", "generate", "404", "null"), and its default is the server's,
// "inferred": a mock managed here behaves as one created any other way. The
// values are UnknownIds in crates/mb-store/src/model.rs; update both together.
func TestMockUnknownIDsMatchesTheAdminAPI(t *testing.T) {
	ctx := context.Background()
	var resp resource.SchemaResponse
	(&mockResource{}).Schema(ctx, resource.SchemaRequest{}, &resp)
	attr, ok := resp.Schema.Attributes["unknown_ids"].(schema.StringAttribute)
	if !ok {
		t.Fatal("mockingbird_mock has no string attribute unknown_ids")
	}
	valid := func(v string) bool {
		req := validator.StringRequest{ConfigValue: types.StringValue(v)}
		for _, val := range attr.Validators {
			var r validator.StringResponse
			val.ValidateString(ctx, req, &r)
			if r.Diagnostics.HasError() {
				return false
			}
		}
		return true
	}
	for _, v := range []string{"inferred", "generate", "404", "null"} {
		if !valid(v) {
			t.Errorf("unknown_ids = %q is refused, but the Admin API accepts it", v)
		}
	}
	for _, v := range []string{"", "not_found", "NULL"} {
		if valid(v) {
			t.Errorf("unknown_ids = %q is accepted, but the Admin API refuses it", v)
		}
	}
	if attr.Default == nil {
		t.Fatal("unknown_ids has no default")
	}
	var def defaults.StringResponse
	attr.Default.DefaultString(ctx, defaults.StringRequest{}, &def)
	if got := def.PlanValue.ValueString(); got != "inferred" {
		t.Errorf("unknown_ids defaults to %q; the server's default is \"inferred\"", got)
	}
}
